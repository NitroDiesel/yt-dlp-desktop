// @vitest-environment node

import { beforeEach, describe, expect, it, vi } from "vitest";
import type { AppSettings, DownloadJob, DownloadRequest, MediaProbe } from "../types/contracts";
import { attempt, readyToAutoUpdate, useAppStore } from "./store";

// The store reads the sidebar preference at import time. Keep these tests
// independent of the Node version and its optional on-disk Web Storage.
vi.hoisted(() => {
  vi.stubGlobal("localStorage", undefined);
});

it("can toggle the sidebar when browser storage is unavailable", () => {
  expect(useAppStore.getState().sidebarCollapsed).toBe(false);
  useAppStore.getState().toggleSidebar();
  expect(useAppStore.getState().sidebarCollapsed).toBe(true);
  useAppStore.getState().toggleSidebar();
});

const api = vi.hoisted(() => ({
  analyze: vi.fn(),
  cancelProbe: vi.fn(),
  checkAppUpdate: vi.fn(),
  installAppUpdate: vi.fn(),
  enqueue: vi.fn(),
  retryJob: vi.fn(),
  reorderJob: vi.fn(),
  clearCompleted: vi.fn(),
}));
vi.mock("../lib/api", () => ({ appApi: api }));

const settings = { autoUpdateApp: true } as AppSettings;

function job(status: DownloadJob["status"]): DownloadJob {
  return {
    id: status,
    request: {} as DownloadJob["request"],
    status,
    progress: {},
    createdAt: "2026-10-30T00:00:00Z",
    diagnostics: [],
  };
}

describe("readyToAutoUpdate", () => {
  beforeEach(() => {
    useAppStore.setState({
      settings,
      appUpdate: { version: "1.2.0", installing: false },
      queue: [job("completed")],
      queuePaused: false,
      newDownloadOpen: false,
      settingsOpen: false,
      removing: undefined,
    });
  });

  const ready = () => readyToAutoUpdate(useAppStore.getState());

  it("installs a found update once nothing would be interrupted", () => {
    expect(ready()).toBe(true);
  });

  it("waits for running and about-to-start downloads", () => {
    useAppStore.setState({ queue: [job("downloading")] });
    expect(ready()).toBe(false);
    useAppStore.setState({ queue: [job("queued")] });
    expect(ready()).toBe(false);
    // A paused queue won't start them, and they resume after the restart.
    useAppStore.setState({ queuePaused: true });
    expect(ready()).toBe(true);
  });

  it("waits while a dialog is open", () => {
    useAppStore.setState({ newDownloadOpen: true });
    expect(ready()).toBe(false);
    useAppStore.setState({ newDownloadOpen: false, settingsOpen: true });
    expect(ready()).toBe(false);
  });

  it("does nothing when automatic updates are off, after a failure, or while installing", () => {
    useAppStore.setState({ settings: { ...settings, autoUpdateApp: false } });
    expect(ready()).toBe(false);
    useAppStore.setState({ settings, appUpdate: { version: "1.2.0", installing: false, error: "offline" } });
    expect(ready()).toBe(false);
    useAppStore.setState({ appUpdate: { version: "1.2.0", installing: true } });
    expect(ready()).toBe(false);
  });
});

describe("App updates", () => {
  const found = { version: "1.3.0", currentVersion: "1.2.0" };
  const update = () => useAppStore.getState().appUpdate;

  beforeEach(() => {
    vi.resetAllMocks();
    api.checkAppUpdate.mockResolvedValue(found);
    api.installAppUpdate.mockRejectedValue("timeout");
    useAppStore.setState({ appUpdate: undefined });
  });

  it("clears a failed install when checked by hand", async () => {
    const { checkAppUpdate, installAppUpdate } = useAppStore.getState();
    await checkAppUpdate();
    await installAppUpdate();
    expect(update()?.error).toBe("timeout");

    await checkAppUpdate();
    expect(update()).toMatchObject({ version: "1.3.0", installing: false, failures: 0 });
    expect(update()?.error).toBeUndefined();
  });

  it("retries by itself at later checks, but not forever", async () => {
    const { checkAppUpdate, installAppUpdate } = useAppStore.getState();
    for (let failure = 1; failure <= 3; failure += 1) {
      await checkAppUpdate(true);
      expect(update()?.error).toBeUndefined();
      await installAppUpdate();
    }
    await checkAppUpdate(true);
    expect(update()?.error).toBe("timeout");

    // A newer release starts over.
    api.checkAppUpdate.mockResolvedValue({ ...found, version: "1.3.1" });
    await checkAppUpdate(true);
    expect(update()).toEqual({ version: "1.3.1", installing: false, failures: 0 });
  });

  it("leaves an install in progress alone", async () => {
    const installing = { version: "1.3.0", installing: true, downloaded: 5, total: 10 };
    useAppStore.setState({ appUpdate: installing });
    api.checkAppUpdate.mockResolvedValue(null);
    await useAppStore.getState().checkAppUpdate(true);
    expect(update()).toEqual(installing);
  });
});

describe("Reading a link", () => {
  const probeOf = (url: string) => ({ url, title: url }) as MediaProbe;

  beforeEach(() => {
    vi.resetAllMocks();
    api.cancelProbe.mockResolvedValue(undefined);
    useAppStore.setState({
      dependencies: [{ kind: "yt_dlp", status: "available", source: "bundled" }],
      draftUrl: "",
      probe: undefined,
      isAnalyzing: false,
      analyzeError: undefined,
      wholePlaylist: false,
    });
  });

  it("drops the analysis of a link that is edited meanwhile", async () => {
    let finish!: (probe: MediaProbe) => void;
    api.analyze.mockReturnValueOnce(new Promise((resolve) => (finish = resolve)));
    const { setDraftUrl, analyze } = useAppStore.getState();
    setDraftUrl("https://e.com/A");
    const reading = analyze("https://e.com/A");

    setDraftUrl("https://e.com/B");
    expect(useAppStore.getState().isAnalyzing).toBe(false);
    expect(api.cancelProbe).toHaveBeenCalledOnce();

    finish(probeOf("https://e.com/A"));
    await reading;
    expect(useAppStore.getState().probe).toBeUndefined();
  });

  it("starts the next analysis only after the cancel has gone through", async () => {
    let cancelled!: () => void;
    api.cancelProbe.mockReturnValue(new Promise<void>((resolve) => (cancelled = resolve)));
    api.analyze.mockReturnValueOnce(new Promise(() => {}));
    api.analyze.mockResolvedValueOnce(probeOf("https://e.com/B"));
    const { setDraftUrl, analyze } = useAppStore.getState();
    void analyze("https://e.com/A");
    setDraftUrl("https://e.com/B");
    const reading = analyze("https://e.com/B");
    expect(api.analyze).toHaveBeenCalledTimes(1);

    cancelled();
    await reading;
    expect(useAppStore.getState().probe?.url).toBe("https://e.com/B");
  });
});

describe("Queue order", () => {
  const queued = (id: string): DownloadJob => ({ ...job("queued"), id });
  const order = () => useAppStore.getState().queue.map((item) => item.id);
  const request = {} as DownloadRequest;

  beforeEach(() => {
    vi.resetAllMocks();
    useAppStore.setState({
      filter: "completed",
      queue: [queued("a"), queued("b")],
      history: [],
      picked: ["a"],
      inspector: null,
      actionError: undefined,
    });
  });

  it("puts a download added to the queue last and one started now first", async () => {
    api.enqueue.mockResolvedValueOnce(queued("later")).mockResolvedValueOnce(queued("now"));
    await useAppStore.getState().enqueue(request, false);
    await useAppStore.getState().enqueue(request, true);
    expect(order()).toEqual(["now", "a", "b", "later"]);
    // The filter changed, so the old picks are gone.
    expect(useAppStore.getState()).toMatchObject({ filter: "downloading", picked: [] });
  });

  it("puts a retry first", async () => {
    api.retryJob.mockResolvedValue(queued("again"));
    await useAppStore.getState().retry("a");
    expect(order()).toEqual(["again", "a", "b"]);
  });

  it("keeps a newer copy that an event delivered before the reply", async () => {
    api.enqueue.mockImplementation(async () => {
      useAppStore.getState().updateJob({ ...queued("now"), status: "downloading" });
      return queued("now");
    });
    await useAppStore.getState().enqueue(request, true);
    expect(order()).toEqual(["now", "a", "b"]);
    expect(useAppStore.getState().queue[0].status).toBe("downloading");
  });

  it("applies waiting IDs to the latest queue without reviving removals or losing events", async () => {
    const live = { ...queued("b"), status: "downloading" as const, progress: { percent: 40 } };
    const running = job("downloading");
    useAppStore.setState({ queue: [queued("gone"), queued("a"), running, queued("b")] });
    api.reorderJob.mockImplementationOnce(async () => {
      useAppStore.setState(({ queue }) => ({ queue: queue.slice(1) }));
      useAppStore.getState().updateJob(live);
      useAppStore.getState().updateJob(queued("later"));
      api.enqueue.mockResolvedValueOnce(queued("now"));
      await useAppStore.getState().enqueue(request, true);
      return ["gone", "b", "a"];
    });
    await useAppStore.getState().reorder("b", "up");
    expect(order()).toEqual(["now", "b", "downloading", "a", "later"]);
    expect(useAppStore.getState().queue[1]).toBe(live);
    expect(useAppStore.getState().queue[2]).toBe(running);
  });

  it("runs consecutive moves in click order even when the first reply is slow", async () => {
    const { reorder, updateJob } = useAppStore.getState();
    updateJob(queued("c"));
    let finish!: (ids: string[]) => void;
    api.reorderJob
      .mockReturnValueOnce(new Promise((resolve) => (finish = resolve)))
      .mockResolvedValueOnce(["c", "a", "b"]);
    const first = reorder("c", "up");
    const second = reorder("c", "up");
    await Promise.resolve();
    expect(api.reorderJob).toHaveBeenCalledOnce();
    finish(["a", "c", "b"]);
    await Promise.all([first, second]);
    expect(api.reorderJob).toHaveBeenCalledTimes(2);
    expect(order()).toEqual(["c", "a", "b"]);
  });

  it("reports a failed move and still runs the next one", async () => {
    const { reorder } = useAppStore.getState();
    api.reorderJob.mockRejectedValueOnce("busy").mockResolvedValueOnce(["b", "a"]);
    const first = reorder("a", "down");
    const second = reorder("b", "up");
    await expect(first).rejects.toBe("busy");
    await second;
    expect(order()).toEqual(["b", "a"]);
  });

  it("keeps the details of another download open when the list is cleared", async () => {
    useAppStore.setState({ inspector: { kind: "job", id: "a" } });
    await useAppStore.getState().clearCompleted();
    expect(useAppStore.getState().inspector).toEqual({ kind: "job", id: "a" });
  });

  it("reports why an action failed until the next one", async () => {
    await attempt("Couldn't open the file", () => Promise.reject("The file is gone"));
    expect(useAppStore.getState().actionError).toBe("Couldn't open the file. The file is gone.");
    await attempt("Couldn't open the file", async () => undefined);
    expect(useAppStore.getState().actionError).toBeUndefined();
  });
});

describe("Selecting several downloads", () => {
  // Newest first, so the table order is d, c, b, a.
  const finished = ["a", "b", "c", "d"].map((id, index) => ({
    ...job("completed"),
    id,
    finishedAt: `2026-10-30T00:0${index}:00Z`,
  }));
  const failed = { ...job("failed"), id: "e", finishedAt: "2026-10-30T00:05:00Z" };

  beforeEach(() => {
    useAppStore.setState({
      filter: "completed",
      queue: [],
      history: [...finished, failed],
      inspector: null,
      picked: [],
      pickAnchor: undefined,
    });
  });

  const picked = () => useAppStore.getState().picked;

  it("keeps details open when the current filter has nothing to select", () => {
    const { selectJob, pickAll } = useAppStore.getState();
    selectJob("c");
    useAppStore.setState({ filter: "downloading" });
    pickAll();
    expect(useAppStore.getState().inspector).toEqual({ kind: "job", id: "c" });
  });

  it("adds rows with Ctrl-click, starting from the open row, and drops them again", () => {
    const { selectJob } = useAppStore.getState();
    selectJob("c");
    expect(useAppStore.getState().inspector).toEqual({ kind: "job", id: "c" });
    expect(picked()).toEqual([]);

    selectJob("a", "toggle");
    expect(picked()).toEqual(["c", "a"]);
    expect(useAppStore.getState().inspector).toBeNull();
    selectJob("c", "toggle");
    expect(picked()).toEqual(["a"]);
  });

  it("picks a range with Shift-click from the last clicked row, in table order", () => {
    const { selectJob } = useAppStore.getState();
    selectJob("d");
    selectJob("b", "range");
    expect(picked()).toEqual(["d", "c", "b"]);
    expect(useAppStore.getState().inspector).toBeNull();
    selectJob("a", "range");
    expect(picked()).toEqual(["d", "c", "b", "a"]);
  });

  it("selects only the rows of the current filter, and a plain click or new filter clears it", () => {
    const { pickAll, selectJob, showDownloads } = useAppStore.getState();
    selectJob("c");
    pickAll();
    expect(picked()).toEqual(["d", "c", "b", "a"]);
    expect(useAppStore.getState().inspector).toBeNull();

    selectJob("b");
    expect(picked()).toEqual([]);

    pickAll();
    showDownloads("all");
    expect(picked()).toEqual([]);
    pickAll();
    expect(picked()).toEqual(["e", "d", "c", "b", "a"]);
  });
});
