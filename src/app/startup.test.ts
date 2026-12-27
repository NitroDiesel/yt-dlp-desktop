import { beforeEach, describe, expect, it, vi } from "vitest";
import type { AppSettings, DependencyInfo, DownloadJob, MediaProbe } from "../types/contracts";
import { engineReady, useAppStore } from "./store";

const api = vi.hoisted(() => ({
  initialize: vi.fn(),
  onJobChanged: vi.fn(),
  onDependenciesChanged: vi.fn(),
  onAppUpdateProgress: vi.fn(),
  refreshDependencies: vi.fn(),
  refreshHardwareAcceleration: vi.fn(),
  updateEngine: vi.fn(),
  saveSettings: vi.fn(),
  analyze: vi.fn(),
}));
vi.mock("../lib/api", () => ({ appApi: api }));

const ready: DependencyInfo[] = [{ kind: "yt_dlp", status: "available", source: "managed" }];
const missing: DependencyInfo[] = [{ kind: "yt_dlp", status: "missing", source: "not_found" }];
const settings = { autoUpdateApp: false } as AppSettings;
const state = useAppStore.getState;

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => { resolve = done; });
  return { promise, resolve };
}

describe("Startup", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    useAppStore.setState(useAppStore.getInitialState(), true);
    api.onJobChanged.mockResolvedValue(vi.fn());
    api.onDependenciesChanged.mockResolvedValue(vi.fn());
    api.initialize.mockResolvedValue({ settings, queue: [], history: [], queuePaused: true });
  });

  it("keeps live jobs and pause state while versions are pending, even on a double mount", async () => {
    const tools = deferred<DependencyInfo[]>();
    api.refreshDependencies.mockReturnValue(tools.promise);
    const queued = { id: "one", status: "queued" } as DownloadJob;
    const active = { ...queued, status: "downloading" };
    const done = { ...queued, status: "completed" };
    api.initialize.mockImplementation(async () => {
      api.onJobChanged.mock.calls[0][0](active);
      return { settings, queue: [queued], history: [], queuePaused: true };
    });
    await Promise.all([state().initialize(), state().initialize()]);
    expect(api.onJobChanged).toHaveBeenCalledOnce();
    expect(api.refreshDependencies).toHaveBeenCalledOnce();
    expect(api.refreshHardwareAcceleration).not.toHaveBeenCalled();
    expect(state()).toMatchObject({ initialized: true, queue: [active], queuePaused: true });
    expect(engineReady(state().dependencies)).toBeUndefined();
    api.onJobChanged.mock.calls[0][0](done);
    tools.resolve(missing);
    await vi.waitFor(() => expect(state().dependencies).toEqual(missing));
    expect(state()).toMatchObject({ queue: [done], history: [done], queuePaused: true });
    expect(state().fatalError).toBeUndefined();
  });

  it("releases listeners on a failed snapshot and recovers from a failed check separately", async () => {
    const unlisten = vi.fn();
    api.onJobChanged.mockResolvedValueOnce(unlisten);
    api.initialize.mockRejectedValueOnce("database unavailable");
    await state().initialize();
    expect(state().fatalError).toBe("database unavailable");
    expect(unlisten).toHaveBeenCalledOnce();
    expect(api.refreshDependencies).not.toHaveBeenCalled();
    api.refreshDependencies.mockRejectedValueOnce("disconnected").mockResolvedValueOnce(ready);
    await state().initialize();
    await vi.waitFor(() => expect(state().dependencies).toEqual([]));
    expect(state().fatalError).toBeUndefined();
    api.refreshHardwareAcceleration.mockResolvedValue({ status: "available" });
    await state().refreshEngineStatus();
    expect(state().dependencies).toEqual(ready);
  });

  it.each(["path", "automatic update", "manual update", "Check again"])(
    "keeps the newer result when %s overtakes a slow launch check",
    async (action) => {
      const tools = deferred<DependencyInfo[]>();
      api.refreshDependencies.mockReturnValueOnce(tools.promise).mockResolvedValueOnce(ready);
      await state().initialize();
      if (action === "path") {
        const saved = { ...settings, ytDlpPath: "new-tool" };
        api.saveSettings.mockResolvedValue(saved);
        await state().saveSettings(saved);
      } else if (action === "automatic update") {
        api.onDependenciesChanged.mock.calls[0][0]();
      } else if (action === "manual update") {
        await state().updateEngine();
      } else {
        api.refreshHardwareAcceleration.mockResolvedValue({ status: "available" });
        await state().refreshEngineStatus();
      }
      await vi.waitFor(() => expect(state().dependencies).toEqual(ready));
      tools.resolve(missing);
      await tools.promise;
      await Promise.resolve();
      expect(state().dependencies).toEqual(ready);
    },
  );

  it("returns the check after an update even when Check again overtakes it", async () => {
    const updated = [{ ...ready[0], version: "2026.08.19" }];
    const tools = deferred<DependencyInfo[]>();
    api.refreshHardwareAcceleration.mockResolvedValue({ status: "available" });
    api.refreshDependencies.mockReturnValueOnce(tools.promise).mockResolvedValueOnce(ready);
    const updating = state().updateEngine();
    await vi.waitFor(() => expect(api.refreshDependencies).toHaveBeenCalledOnce());
    await state().refreshEngineStatus();
    tools.resolve(updated);
    expect(await updating).toEqual(updated);
    expect(state().dependencies).toEqual(ready);
  });

  it("ignores a late GPU result after the FFmpeg path changes", async () => {
    const old = deferred<unknown>();
    const saved = { ...settings, ffmpegPath: "new-ffmpeg" };
    const current = { status: "available", encoders: [], message: "new" };
    api.saveSettings.mockResolvedValue(saved);
    api.refreshDependencies.mockResolvedValue(ready);
    api.refreshHardwareAcceleration.mockReturnValueOnce(old.promise).mockResolvedValueOnce(current);
    const checking = state().refreshEngineStatus();
    await state().saveSettings(saved);
    old.resolve({ ...current, message: "old" });
    await checking;
    expect(state().hardwareAcceleration).toEqual(current);
  });

  it("reads a pasted link during the launch check and stops only when yt-dlp is missing", async () => {
    const url = "https://example.com/video";
    const tools = deferred<DependencyInfo[]>();
    const probe = { url } as MediaProbe;
    api.refreshDependencies.mockReturnValueOnce(tools.promise);
    api.analyze.mockResolvedValue(probe);
    await state().initialize();
    state().openNewDownload(url);
    await vi.waitFor(() => expect(state().probe).toBe(probe));
    expect(state().dependencies).toBeUndefined();

    tools.resolve(missing);
    await vi.waitFor(() => expect(state().dependencies).toEqual(missing));
    await state().analyze(url);
    expect(api.analyze).toHaveBeenCalledOnce();
  });
});
