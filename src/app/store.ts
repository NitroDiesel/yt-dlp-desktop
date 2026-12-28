import { create } from "zustand";
import { appApi } from "../lib/api";
import { asSentence } from "../lib/format";
import {
  filterFor,
  findJob,
  hasDeletableFile,
  isRunning,
  isStopped,
  isVideoInPlaylist,
  jobTitle,
  removalSelection,
  removableFiles,
  visibleDownloads,
  type DownloadFilter,
} from "../lib/jobs";
import type {
  AppSettings,
  AppSnapshot,
  AppUpdateInfo,
  DependencyInfo,
  DownloadJob,
  DownloadRequest,
  MediaProbe,
  HardwareAccelerationInfo,
} from "../types/contracts";

/** The most downloads the backend removes in one request. */
const REMOVAL_BATCH = 500;

export type Inspector = { kind: "job"; id: string } | null;
export type SettingsSection =
  | "downloads"
  | "network"
  | "engine"
  | "gpu"
  | "appearance"
  | "updates";

/** A newer release found on GitHub, and how far installing it has come. */
export interface AppUpdateState {
  version: string;
  installing: boolean;
  downloaded?: number;
  total?: number;
  error?: string;
  /** Failed installs since the last manual check; limits automatic retries. */
  failures?: number;
}

/** A plain click picks one row; Ctrl/⌘ adds or drops a row; Shift picks a range. */
export type SelectMode = "only" | "toggle" | "range";

export interface PendingRemoval {
  jobIds: string[];
  /** Selected downloads left out because they are still running. */
  skipped: number;
}

interface AppState {
  filter: DownloadFilter;
  /** Settings is a modal over the downloads list. */
  settingsOpen: boolean;
  settingsSection: SettingsSection;
  appUpdate?: AppUpdateState;
  inspector: Inspector;
  /**
   * Rows picked together with Ctrl/⌘ or Shift, Select all, or Ctrl/⌘+A, in table
   * order. Empty when only the row in Download details is selected.
   */
  picked: string[];
  /** Where the next Shift-click range starts. */
  pickAnchor?: string;
  newDownloadOpen: boolean;
  /** Downloads waiting in the Remove dialog for the keep-or-delete-files choice. */
  removing?: PendingRemoval;
  /** Hidden sidebar; remembered on this device across launches. */
  sidebarCollapsed: boolean;
  /** Link in the New download dialog; also filled by paste-anywhere. */
  draftUrl: string;
  /** The link names a video inside a playlist, and the whole playlist was chosen. */
  wholePlaylist: boolean;
  /** Why the last action on a download failed; shown above the status bar. */
  actionError?: string;
  initialized: boolean;
  fatalError?: string;
  settings?: AppSettings;
  /** Undefined while checking, empty if the command itself failed. */
  dependencies?: DependencyInfo[];
  hardwareAcceleration?: HardwareAccelerationInfo;
  queue: DownloadJob[];
  history: DownloadJob[];
  queuePaused: boolean;
  probe?: MediaProbe;
  isAnalyzing: boolean;
  analysisRevision: number;
  analyzeError?: string;
  showDownloads: (filter?: DownloadFilter) => void;
  showSettings: (section?: SettingsSection) => void;
  closeSettings: () => void;
  setSettingsSection: (section: SettingsSection) => void;
  /**
   * Looks for a new release. A manual check clears a failed install so it can be
   * tried again; an automatic one does so only a few times per release.
   */
  checkAppUpdate: (automatic?: boolean) => Promise<AppUpdateInfo | null>;
  installAppUpdate: () => Promise<void>;
  openNewDownload: (url?: string) => void;
  closeNewDownload: () => void;
  selectJob: (jobId: string, mode?: SelectMode) => void;
  /** Picks every row in the current filter. */
  pickAll: () => void;
  clearPicked: () => void;
  closeInspector: () => void;
  toggleSidebar: () => void;
  /** Changes the link and drops what was read, or is being read, from the old one. */
  setDraftUrl: (url: string) => void;
  setWholePlaylist: (wholePlaylist: boolean) => void;
  initialize: () => Promise<void>;
  analyze: (url: string, noPlaylist?: boolean) => Promise<void>;
  cancelAnalysis: () => Promise<void>;
  clearProbe: () => void;
  enqueue: (
    request: DownloadRequest,
    startImmediately: boolean,
  ) => Promise<DownloadJob>;
  updateJob: (job: DownloadJob) => void;
  cancel: (jobId: string) => Promise<void>;
  retry: (jobId: string) => Promise<void>;
  /**
   * Removes a single download at once, or asks first when a file could be deleted
   * too or several downloads go together. Running downloads are left out.
   */
  requestRemove: (jobIds: string | string[]) => void;
  cancelRemove: () => void;
  /**
   * Removes downloads from the list, first moving their files to the trash when
   * asked. A download whose file can't be moved stays, and so does the dialog.
   * Downloads that have started since stay too, and the app says so.
   */
  removeJobs: (jobIds: string[], deleteFiles?: boolean) => Promise<void>;
  clearCompleted: () => Promise<void>;
  reorder: (jobId: string, direction: "up" | "down") => Promise<void>;
  setPaused: (paused: boolean) => Promise<void>;
  saveSettings: (settings: AppSettings) => Promise<void>;
  /** Returns the check made after the update, even if a newer one overtook it. */
  updateEngine: () => Promise<DependencyInfo[]>;
  rememberDownloadDirectory: (directory: string) => Promise<void>;
  ensureHardwareAcceleration: () => void;
  checkDependencies: () => Promise<DependencyInfo[]>;
  refreshEngineStatus: () => Promise<void>;
}

/** Window-layout preference, so it lives with the webview rather than in app settings. */
const SIDEBAR_KEY = "sidebar-collapsed";

function readSidebarCollapsed(): boolean {
  try {
    return localStorage.getItem(SIDEBAR_KEY) === "true";
  } catch {
    return false;
  }
}

function mergeJob(items: DownloadJob[], job: DownloadJob): DownloadJob[] {
  const index = items.findIndex((item) => item.id === job.id);
  if (index < 0) return [...items, job];
  const next = items.slice();
  next[index] = job;
  return next;
}

/**
 * Puts a new job where the backend queues it: first when it starts now, last
 * otherwise. An event may have delivered a newer copy already; that one stays.
 */
function placeJob(queue: DownloadJob[], job: DownloadJob, first: boolean): DownloadJob[] {
  const newest = queue.find((item) => item.id === job.id) ?? job;
  const others = queue.filter((item) => item.id !== job.id);
  return first ? [newest, ...others] : [...others, newest];
}

/** Refill only the slots shared by the reply and the current queue. A job
 * may have started, disappeared or arrived while the move was in flight. */
function applyQueueOrder(queue: DownloadJob[], ids: string[]): DownloadJob[] {
  const waiting = new Map<string, DownloadJob | undefined>();
  for (const id of ids) waiting.set(id, undefined);
  for (const job of queue) {
    if (waiting.has(job.id)) waiting.set(job.id, job);
  }
  const ordered = [...waiting.values()].filter((job) => job !== undefined);
  let next = 0;
  return queue.map((job) => (waiting.has(job.id) ? ordered[next++] : job));
}

/** Runs a download action and shows why it failed above the status bar. */
export async function attempt(failure: string, action: () => Promise<unknown>): Promise<void> {
  useAppStore.setState({ actionError: undefined });
  try {
    await action();
  } catch (error) {
    useAppStore.setState({ actionError: `${failure}. ${asSentence(error)}` });
  }
}

let initializing = false;
let dependencyRevision = 0;
let hardwareRequest: Promise<HardwareAccelerationInfo> | undefined;

/** A probe of the previous FFmpeg must not replace the new path's capabilities. */
async function checkHardware(force: boolean) {
  const request = appApi.refreshHardwareAcceleration(force);
  hardwareRequest = request;
  try {
    const hardwareAcceleration = await request;
    if (hardwareRequest === request) useAppStore.setState({ hardwareAcceleration });
  } finally {
    if (hardwareRequest === request) hardwareRequest = undefined;
  }
}

export function engineReady(dependencies?: DependencyInfo[]): boolean | undefined {
  return dependencies?.some((tool) => tool.kind === "yt_dlp" && tool.status === "available");
}

// Each move depends on the previous swap. Send them in click order.
let pendingMove = Promise.resolve();

/** A cancel still on its way, so it can't stop the analysis started after it. */
let probeCancel: Promise<void> | undefined;

function cancelProbe(): Promise<void> {
  const request = appApi
    .cancelProbe()
    .catch(() => undefined)
    .finally(() => {
      if (probeCancel === request) probeCancel = undefined;
    });
  probeCancel = request;
  return request;
}

/** Automatic installs of one release before it waits for a manual check. */
const MAX_UPDATE_FAILURES = 3;

/** How often a running app looks for a new release; it also checks at launch. */
const APP_UPDATE_INTERVAL = 6 * 60 * 60 * 1000;
let appUpdateTimer: ReturnType<typeof setInterval> | undefined;

/**
 * Automatic updates install only when nothing would be interrupted: no download
 * running or about to start, and no dialog open.
 */
export function readyToAutoUpdate(state: AppState): boolean {
  const update = state.appUpdate;
  if (!update || update.installing || update.error || !state.settings?.autoUpdateApp)
    return false;
  if (state.newDownloadOpen || state.settingsOpen || state.removing) return false;
  return state.queue.every(
    (job) => !isRunning(job.status) && (job.status !== "queued" || state.queuePaused),
  );
}

export const useAppStore = create<AppState>((set, get) => ({
  filter: "all",
  settingsOpen: false,
  settingsSection: "downloads",
  inspector: null,
  picked: [],
  newDownloadOpen: false,
  sidebarCollapsed: readSidebarCollapsed(),
  draftUrl: "",
  wholePlaylist: false,
  initialized: false,
  queue: [],
  history: [],
  queuePaused: false,
  isAnalyzing: false,
  analysisRevision: 0,
  showDownloads: (filter) =>
    set((state) =>
      filter && filter !== state.filter
        ? { settingsOpen: false, filter, picked: [], pickAnchor: undefined }
        : { settingsOpen: false },
    ),
  showSettings: (section) =>
    set((state) => ({
      settingsOpen: true,
      newDownloadOpen: false,
      settingsSection: section ?? state.settingsSection,
    })),
  closeSettings: () => set({ settingsOpen: false }),
  setSettingsSection: (settingsSection) => set({ settingsSection }),
  checkAppUpdate: async (automatic = false) => {
    const update = await appApi.checkAppUpdate();
    set(({ appUpdate: known }) => {
      if (known?.installing) return {};
      if (!update) return { appUpdate: undefined };
      const failures = known?.version === update.version ? (known.failures ?? 0) : 0;
      if (automatic && failures >= MAX_UPDATE_FAILURES) return {};
      return {
        appUpdate: {
          version: update.version,
          installing: false,
          failures: automatic ? failures : 0,
        },
      };
    });
    return update;
  },
  installAppUpdate: async () => {
    const update = get().appUpdate;
    if (!update || update.installing) return;
    const { version, failures = 0 } = update;
    set({ appUpdate: { version, installing: true, failures } });
    try {
      // Resolves only if the restart fails; otherwise the app closes here.
      await appApi.installAppUpdate();
    } catch (error) {
      set({
        appUpdate: { version, installing: false, error: String(error), failures: failures + 1 },
      });
    }
  },
  openNewDownload: (url) => {
    set({ settingsOpen: false, newDownloadOpen: true });
    get().ensureHardwareAcceleration();
    if (url) {
      // A video inside a playlist starts as "just this video"; the dialog can widen it.
      set({ draftUrl: url, wholePlaylist: false });
      if (isVideoInPlaylist(url)) void get().analyze(url, true);
      else void get().analyze(url);
    }
  },
  closeNewDownload: () => {
    if (get().isAnalyzing) void get().cancelAnalysis();
    set({
      newDownloadOpen: false,
      draftUrl: "",
      wholePlaylist: false,
      probe: undefined,
      analyzeError: undefined,
    });
  },
  selectJob: (jobId, mode = "only") => {
    if (mode === "only") {
      set({ inspector: { kind: "job", id: jobId }, picked: [], pickAnchor: jobId });
      return;
    }
    const { queue, history, filter, inspector, pickAnchor, picked } = get();
    const order = visibleDownloads(queue, history, filter).map((job) => job.id);
    // Picking more rows starts from the row already open in Download details.
    const open = inspector?.kind === "job" && order.includes(inspector.id) ? inspector.id : undefined;
    if (mode === "toggle") {
      const current = new Set(picked);
      if (open && !order.some((id) => current.has(id))) current.add(open);
      if (current.has(jobId)) current.delete(jobId);
      else current.add(jobId);
      set({ inspector: null, picked: order.filter((id) => current.has(id)), pickAnchor: jobId });
      return;
    }
    const from = order.indexOf(pickAnchor ?? open ?? jobId);
    const to = order.indexOf(jobId);
    const start = from < 0 ? to : Math.min(from, to);
    const end = from < 0 ? to : Math.max(from, to);
    set({ inspector: null, picked: order.slice(start, end + 1), pickAnchor: order[from] ?? jobId });
  },
  pickAll: () => {
    const { queue, history, filter } = get();
    const picked = visibleDownloads(queue, history, filter).map((job) => job.id);
    if (picked.length) set({ inspector: null, picked });
  },
  clearPicked: () => set({ picked: [] }),
  closeInspector: () => set({ inspector: null }),
  toggleSidebar: () => {
    const sidebarCollapsed = !get().sidebarCollapsed;
    set({ sidebarCollapsed });
    try {
      localStorage.setItem(SIDEBAR_KEY, String(sidebarCollapsed));
    } catch {
      // Storage can be unavailable; the toggle still works for this session.
    }
  },
  setDraftUrl: (draftUrl) => {
    const { draftUrl: previous, isAnalyzing, analysisRevision } = get();
    if (draftUrl === previous) return;
    set({
      draftUrl,
      probe: undefined,
      analyzeError: undefined,
      isAnalyzing: false,
      analysisRevision: analysisRevision + 1,
      ...(draftUrl.trim() !== previous.trim() && { wholePlaylist: false }),
    });
    if (isAnalyzing) void cancelProbe();
  },
  setWholePlaylist: (wholePlaylist) => set({ wholePlaylist }),
  updateEngine: async () => {
    await appApi.updateEngine();
    return get().checkDependencies();
  },
  checkDependencies: async () => {
    // The daily update, Check again or a new path can overtake the startup scan.
    const revision = ++dependencyRevision;
    const dependencies = await appApi.refreshDependencies().catch(() => []);
    if (revision === dependencyRevision) set({ dependencies });
    return dependencies;
  },
  initialize: async () => {
    if (initializing || (get().initialized && !get().fatalError)) return;
    initializing = true;
    const listeners: Array<() => void> = [];
    try {
      // The scheduler is already running. Preserve events during the snapshot
      // without letting the snapshot overwrite newer progress or completion.
      const changes = new Map<string, DownloadJob>();
      let loading = true;
      listeners.push(await appApi.onJobChanged((job) => {
        if (loading) changes.set(job.id, job);
        else get().updateJob(job);
      }));
      listeners.push(await appApi.onDependenciesChanged(() => {
        if (!loading) void get().checkDependencies();
      }));
      const snapshot: AppSnapshot = await appApi.initialize();
      loading = false;
      set({ ...snapshot, initialized: true, fatalError: undefined, dependencies: undefined });
      for (const job of changes.values()) get().updateJob(job);
      changes.clear();
      void get().checkDependencies();
      if (!appUpdateTimer) {
        await appApi.onAppUpdateProgress(({ downloaded, total }) =>
          set((state) => ({
            appUpdate: state.appUpdate && { ...state.appUpdate, downloaded, total },
          })),
        );
        const check = () => {
          if (get().settings?.autoUpdateApp) void get().checkAppUpdate(true).catch(() => null);
        };
        appUpdateTimer = setInterval(check, APP_UPDATE_INTERVAL);
        check();
        useAppStore.subscribe((state) => {
          if (readyToAutoUpdate(state)) void state.installAppUpdate();
        });
      }
    } catch (error) {
      for (const unlisten of listeners) unlisten();
      set({ initialized: true, fatalError: String(error) });
    } finally {
      initializing = false;
    }
  },
  analyze: async (url, noPlaylist = false) => {
    // Don't wait for a running check. Rust reports a missing yt-dlp itself.
    if (engineReady(get().dependencies) === false) return;
    const revision = get().analysisRevision + 1;
    set({
      isAnalyzing: true,
      analyzeError: undefined,
      probe: undefined,
      analysisRevision: revision,
    });
    try {
      if (probeCancel) await probeCancel;
      if (get().analysisRevision !== revision) return;
      const probe = await appApi.analyze(url, noPlaylist);
      if (get().analysisRevision === revision) set({ probe });
    } catch (error) {
      if (get().analysisRevision === revision)
        set({ analyzeError: String(error) });
    } finally {
      if (get().analysisRevision === revision) set({ isAnalyzing: false });
    }
  },
  cancelAnalysis: async () => {
    set((state) => ({
      analysisRevision: state.analysisRevision + 1,
      isAnalyzing: false,
      analyzeError: undefined,
      probe: undefined,
    }));
    await cancelProbe();
  },
  clearProbe: () => set({ probe: undefined, analyzeError: undefined }),
  enqueue: async (request, startImmediately) => {
    const job = await appApi.enqueue(request, startImmediately, get().probe?.title);
    set((state) => ({
      queue: placeJob(state.queue, job, startImmediately),
      filter: state.filter === "all" ? "all" : "downloading",
      picked: [],
      pickAnchor: job.id,
      draftUrl: "",
      wholePlaylist: false,
      probe: undefined,
      newDownloadOpen: false,
      inspector: { kind: "job", id: job.id },
    }));
    return job;
  },
  updateJob: (job) =>
    set((state) => ({
      queue: mergeJob(state.queue, job),
      history:
        filterFor(job.status) !== "downloading" && job.status !== "interrupted"
          ? mergeJob(state.history, job)
          : state.history,
    })),
  cancel: async (jobId) => appApi.cancelJob(jobId),
  retry: async (jobId) => {
    const job = await appApi.retryJob(jobId);
    set((state) => ({
      queue: placeJob(state.queue, job, true),
      inspector:
        state.inspector?.kind === "job" && state.inspector.id === jobId
          ? { kind: "job", id: job.id }
          : state.inspector,
    }));
  },
  requestRemove: (jobIds) => {
    const { queue, history } = get();
    const { jobs } = removalSelection(queue, history, Array.isArray(jobIds) ? jobIds : [jobIds]);
    const removable = jobs.filter((job) => !isRunning(job.status));
    if (removable.length === 0) return;
    const ids = removable.map((job) => job.id);
    if (jobs.length === 1 && !hasDeletableFile(removable[0]))
      void attempt("Couldn't remove the download", () => get().removeJobs(ids));
    else set({ removing: { jobIds: ids, skipped: jobs.length - removable.length } });
  },
  cancelRemove: () => set({ removing: undefined }),
  removeJobs: async (jobIds, deleteFiles = false) => {
    const { queue, history } = get();
    const { jobs, queued, recorded } = removalSelection(queue, history, jobIds);
    const leaving = jobs.filter((job) => !isRunning(job.status));
    const started = jobs.filter((job) => isRunning(job.status));

    const removeEntry = async (jobId: string) => {
      // The queue refuses a download that has just started, so it goes first.
      if (queued.has(jobId)) await appApi.removeQueueJob(jobId);
      if (recorded.has(jobId)) await appApi.removeHistory(jobId);
    };
    const failures = new Map<string, unknown>();
    const removed = new Set<string>();
    const settle = async (jobId: string, work: () => Promise<void>) => {
      try {
        await work();
        removed.add(jobId);
      } catch (reason) {
        failures.set(jobId, reason);
      }
    };

    // Only downloads without partial files to clean up go together. The backend
    // checks again, and an entry leaves the list only when its reply says so.
    const together =
      !deleteFiles && leaving.length > 1
        ? [...new Set(leaving.filter((job) => !isStopped(job.status)).map((job) => job.id))]
        : [];
    const batched = new Set(together);
    const removeTogether = async () => {
      for (let start = 0; start < together.length; start += REMOVAL_BATCH) {
        const ids = together.slice(start, start + REMOVAL_BATCH);
        try {
          const results = await appApi.removeUnstoppedJobs(ids);
          const outcomes = new Map(results.map((result) => [result.jobId, result.outcome]));
          await Promise.all(
            ids.map((id) =>
              settle(id, async () => {
                const outcome = outcomes.get(id);
                if (outcome === "removed" || outcome === "missing") return;
                if (outcome === "running")
                  throw "This download is running. Stop it before removing it";
                if (outcome !== "kept") throw "The app didn't confirm this removal. Try again";
                // It stopped meanwhile, so it may be in history by now as well.
                await appApi.removeQueueJob(id);
                await appApi.removeHistory(id);
              }),
            ),
          );
        } catch (reason) {
          for (const id of ids) failures.set(id, reason);
        }
      }
    };

    const files = deleteFiles ? removableFiles(leaving, queue, history).files : [];
    const withFile = new Set(files.flat());
    await Promise.all([
      removeTogether(),
      ...leaving
        .filter((job) => !withFile.has(job.id) && !batched.has(job.id))
        .map((job) => settle(job.id, () => removeEntry(job.id))),
      // The backend keeps a file while another entry uses it, so entries sharing one
      // go first and the last of them takes the file along.
      ...files.map(async (sharing) => {
        const last = sharing[sharing.length - 1];
        await Promise.all(
          sharing.slice(0, -1).map((jobId) => settle(jobId, () => removeEntry(jobId))),
        );
        await settle(last, async () => {
          const blocked = sharing.find((id) => failures.has(id));
          if (blocked !== undefined) throw failures.get(blocked);
          await appApi.trashJobOutput(last);
          await removeEntry(last);
        });
      }),
    ]);

    set((state) => ({
      queue: state.queue.filter((job) => !removed.has(job.id)),
      history: state.history.filter((job) => !removed.has(job.id)),
      picked: state.picked.filter((id) => !removed.has(id)),
      removing:
        state.removing && failures.size > 0
          ? { jobIds: jobIds.filter((id) => failures.has(id)), skipped: 0 }
          : undefined,
      actionError:
        started.length === 0
          ? state.actionError
          : started.length === 1
            ? `"${jobTitle(started[0])}" has started, so it stays in the list.`
            : `${started.length} downloads have started, so they stay in the list.`,
      inspector:
        state.inspector?.kind === "job" && removed.has(state.inspector.id)
          ? null
          : state.inspector,
    }));
    const firstFailure = failures.values().next().value;
    if (failures.size === 1) throw firstFailure;
    if (failures.size > 1)
      throw `${failures.size} downloads couldn't be removed, so they stay in the list. ${String(firstFailure)}`;
  },
  clearCompleted: async () => {
    await appApi.clearCompleted();
    set((state) => ({
      queue: state.queue.filter((job) => job.status !== "completed"),
      history: state.history.filter((job) => job.status !== "completed"),
      inspector:
        state.inspector &&
        findJob(state.queue, state.history, state.inspector.id)?.status === "completed"
          ? null
          : state.inspector,
    }));
  },
  reorder: (jobId, direction) => {
    const move = pendingMove.then(async () => {
      const ids = await appApi.reorderJob(jobId, direction);
      set(({ queue }) => ({ queue: applyQueueOrder(queue, ids) }));
    });
    pendingMove = move.catch(() => undefined);
    return move;
  },
  setPaused: async (paused) => {
    await appApi.setQueuePaused(paused);
    set({ queuePaused: paused });
  },
  saveSettings: async (settings) => {
    const previous = get().settings;
    const saved = await appApi.saveSettings(settings);
    set({ settings: saved });
    if (
      previous?.ytDlpPath !== saved.ytDlpPath ||
      previous?.ffmpegPath !== saved.ffmpegPath ||
      previous?.denoPath !== saved.denoPath
    ) {
      set({ dependencies: undefined });
      void get().checkDependencies();
      if (previous?.ffmpegPath !== saved.ffmpegPath) {
        set({
          hardwareAcceleration: {
            status: "checking",
            encoders: [],
            message: "Checking the installed GPU and driver for NVENC or AMF…",
          },
        });
        void checkHardware(false).catch(() => undefined);
      }
    }
  },
  rememberDownloadDirectory: async (directory) => {
    const settings = await appApi.rememberDownloadDirectory(directory);
    set({ settings });
  },
  ensureHardwareAcceleration: () => {
    if (get().hardwareAcceleration?.status !== "checking" || hardwareRequest)
      return;
    void checkHardware(false).catch(() => undefined);
  },
  refreshEngineStatus: async () => {
    await Promise.all([get().checkDependencies(), checkHardware(true)]);
  },
}));
