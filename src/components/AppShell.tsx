import { useEffect, type ReactNode } from "react";
import { useShallow } from "zustand/react/shallow";
import {
  AlertCircle,
  ArrowDown,
  CircleCheck,
  CircleStop,
  Download,
  Layers,
  PanelLeftClose,
  PanelLeftOpen,
  Plus,
  RefreshCw,
  Settings,
  X,
  type LucideIcon,
} from "lucide-react";
import { engineReady, useAppStore } from "../app/store";
import appIcon from "../assets/app-icon.svg";
import {
  countDownloads,
  filterLabels,
  isRunning,
  linkFromText,
  visiblePicks,
  type DownloadFilter,
} from "../lib/jobs";
import { formatBytes } from "../lib/format";
import { isEditable, modifierKey } from "../lib/platform";

const filters: Array<{ filter: DownloadFilter; icon: LucideIcon }> = [
  { filter: "all", icon: Layers },
  { filter: "downloading", icon: Download },
  { filter: "completed", icon: CircleCheck },
  { filter: "stopped", icon: CircleStop },
];


/**
 * Ctrl/⌘+N, Ctrl/⌘+comma, Ctrl/⌘+B, pasting a link anywhere outside a field, and
 * for the downloads list Ctrl/⌘+A, Delete, and Escape. An open dialog keeps its
 * edits: none of these replace it, except that New download reads a pasted link.
 */
function useGlobalShortcuts() {
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      const store = useAppStore.getState();
      const modifier = event.ctrlKey || event.metaKey;
      const dialogOpen =
        store.newDownloadOpen || store.settingsOpen || store.removing !== undefined;
      if (modifier && !event.shiftKey && event.key.toLowerCase() === "n") {
        event.preventDefault();
        if (!dialogOpen) store.openNewDownload();
      } else if (modifier && event.key === ",") {
        event.preventDefault();
        if (!dialogOpen) store.showSettings();
      } else if (modifier && !event.shiftKey && event.key.toLowerCase() === "b") {
        event.preventDefault();
        store.toggleSidebar();
      } else if (dialogOpen || isEditable(event.target)) {
        // The rest belong to the downloads list.
      } else if (modifier && !event.shiftKey && event.key.toLowerCase() === "a") {
        event.preventDefault();
        store.pickAll();
      } else if (event.key === "Delete") {
        const picks = visiblePicks(store);
        const selected = picks.length
          ? picks
          : store.inspector?.kind === "job"
            ? [store.inspector.id]
            : [];
        if (selected.length) {
          event.preventDefault();
          store.requestRemove(selected);
        }
      } else if (event.key === "Escape") {
        if (visiblePicks(store).length) store.clearPicked();
        else if (store.inspector) store.closeInspector();
      }
    };
    const onPaste = (event: ClipboardEvent) => {
      const store = useAppStore.getState();
      if (isEditable(event.target) || store.settingsOpen || store.removing) return;
      const link = linkFromText(event.clipboardData?.getData("text") ?? "");
      if (!link) return;
      event.preventDefault();
      store.openNewDownload(link);
    };
    window.addEventListener("keydown", onKeyDown);
    window.addEventListener("paste", onPaste);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
      window.removeEventListener("paste", onPaste);
    };
  }, []);
}

/**
 * Full width with labels, or a compact icon rail when collapsed. The rail keeps
 * every action and the download counts; names show as tooltips.
 */
function Sidebar({
  collapsed,
  counts,
}: {
  collapsed: boolean;
  counts: ReturnType<typeof countDownloads>;
}) {
  const {
    settingsOpen,
    filter,
    newDownloadOpen,
    showDownloads,
    showSettings,
    openNewDownload,
    toggleSidebar,
  } = useAppStore(
    useShallow((state) => ({
      settingsOpen: state.settingsOpen,
      filter: state.filter,
      newDownloadOpen: state.newDownloadOpen,
      showDownloads: state.showDownloads,
      showSettings: state.showSettings,
      openNewDownload: state.openNewDownload,
      toggleSidebar: state.toggleSidebar,
    })),
  );
  return (
    <aside className="sidebar">
      <div className="sidebar__brand">
        <img className="brand-mark" src={appIcon} alt="" width={22} height={22} />
        <span className="sidebar__label">
          yt-dlp <span>Desktop</span>
        </span>
        <button
          type="button"
          className="icon-button sidebar__toggle"
          aria-label={collapsed ? "Expand sidebar" : "Collapse sidebar"}
          aria-expanded={!collapsed}
          title={`${collapsed ? "Expand" : "Collapse"} sidebar (${modifierKey} B)`}
          onClick={toggleSidebar}
        >
          {collapsed ? (
            <PanelLeftOpen aria-hidden="true" />
          ) : (
            <PanelLeftClose aria-hidden="true" />
          )}
        </button>
      </div>

      <button
        type="button"
        className={`sidebar-row sidebar-row--new ${newDownloadOpen ? "sidebar-row--active" : ""}`}
        onClick={() => openNewDownload()}
        aria-label="New download"
        title={`New download (${modifierKey}+N)`}
      >
        <Plus aria-hidden="true" />
        <span className="sidebar__label">New download</span>
        <kbd className="sidebar__label">{modifierKey} N</kbd>
      </button>

      <nav className="sidebar__nav" aria-label="Downloads">
        {filters.map(({ filter: value, icon: Icon }) => {
          const active = filter === value;
          const count = counts[value];
          return (
            <button
              key={value}
              type="button"
              className={`sidebar-row ${active ? "sidebar-row--active" : ""}`}
              aria-current={active ? "page" : undefined}
              aria-label={count > 0 ? `${filterLabels[value]}, ${count}` : filterLabels[value]}
              title={filterLabels[value]}
              onClick={() => showDownloads(value)}
            >
              <Icon aria-hidden="true" />
              <span className="sidebar__label">{filterLabels[value]}</span>
              {count > 0 && (
                <span className="sidebar-row__count" aria-hidden="true">
                  {count}
                </span>
              )}
            </button>
          );
        })}
      </nav>

      <div className="sidebar__footer">
        <button
          type="button"
          className={`sidebar-row ${settingsOpen ? "sidebar-row--active" : ""}`}
          aria-label="Settings"
          title={`Settings (${modifierKey}+,)`}
          onClick={() => showSettings()}
        >
          <Settings aria-hidden="true" />
          <span className="sidebar__label">Settings</span>
        </button>
      </div>
    </aside>
  );
}

/** A newer release: installs on click, or by itself when idle if automatic updates are on. */
function UpdatePill({ running }: { running: number }) {
  const { appUpdate, installAppUpdate, showSettings } = useAppStore(
    useShallow((state) => ({
      appUpdate: state.appUpdate,
      installAppUpdate: state.installAppUpdate,
      showSettings: state.showSettings,
    })),
  );
  if (!appUpdate) return null;
  const { version, installing, downloaded, total, error } = appUpdate;
  const label = error
    ? "Update failed"
    : installing
      ? total
        ? `Updating ${Math.round(((downloaded ?? 0) / total) * 100)}%`
        : "Updating…"
      : `Update to ${version}`;
  return (
    <button
      type="button"
      className={`update-pill ${error ? "update-pill--error" : ""}`}
      disabled={installing || (!error && running > 0)}
      title={
        error ??
        (running > 0 ? "Available after the current downloads finish" : "Install and restart")
      }
      onClick={() => (error ? showSettings("updates") : void installAppUpdate())}
    >
      <RefreshCw aria-hidden="true" />
      {label}
    </button>
  );
}

/** Aggregate transfer state and engine health, the way download managers report it. */
function StatusBar({ completed, failed }: { completed: number; failed: number }) {
  const { speed, running, waiting } = useAppStore(
    useShallow((state) => {
      let speed = 0;
      let running = 0;
      let waiting = 0;
      for (const job of state.queue) {
        if (job.status === "queued") waiting += 1;
        else if (isRunning(job.status)) {
          running += 1;
          speed += job.progress.speedBytesPerSecond ?? 0;
        }
      }
      // Rounded to 10 KB/s so tiny speed jitter does not re-render the bar.
      return { speed: Math.round(speed / 10_000) * 10_000, running, waiting };
    }),
  );
  const queuePaused = useAppStore((state) => state.queuePaused);
  const ready = useAppStore((state) => engineReady(state.dependencies));
  const showSettings = useAppStore((state) => state.showSettings);

  return (
    <footer className="status-bar">
      <span className="status-bar__speed" title="Total download speed">
        <ArrowDown aria-hidden="true" />
        <span className="mono">{formatBytes(speed)}/s</span>
      </span>
      <span className="status-bar__counts">
        <span>Active {running}</span>
        <span>Waiting {waiting}</span>
        <span>Completed {completed}</span>
        <span>Failed {failed}</span>
      </span>
      {queuePaused && <span className="status-bar__paused">Queue paused</span>}
      <UpdatePill running={running} />
      <button
        type="button"
        className={`engine-pill ${ready === false ? "engine-pill--warning" : ""}`}
        onClick={() => showSettings("engine")}
        title="Download engine status. Opens Settings."
      >
        {ready === undefined ? <RefreshCw aria-hidden="true" size={12} /> : (
          <span className="engine-pill__dot" aria-hidden="true" />
        )}
        {ready === undefined ? "Checking engine…" : ready ? "Engine ready" : "Engine needs attention"}
      </button>
    </footer>
  );
}

/** Why the last action on a download failed, until it is dismissed or another one runs. */
function ActionError() {
  const message = useAppStore((state) => state.actionError);
  if (!message) return null;
  return (
    <div className="action-error" role="alert">
      <AlertCircle aria-hidden="true" />
      <p>{message}</p>
      <button
        type="button"
        className="icon-button icon-button--small"
        aria-label="Dismiss"
        title="Dismiss"
        onClick={() => useAppStore.setState({ actionError: undefined })}
      >
        <X />
      </button>
    </div>
  );
}

export function AppShell({
  children,
  inspector,
}: {
  children: ReactNode;
  inspector?: ReactNode;
}) {
  useGlobalShortcuts();
  const collapsed = useAppStore((state) => state.sidebarCollapsed);
  const counts = useAppStore(
    useShallow((state) => countDownloads(state.queue, state.history)),
  );
  return (
    <div className={`app${collapsed ? " app--sidebar-collapsed" : ""}`}>
      <a className="skip-link" href="#main-content">
        Skip to content
      </a>
      <Sidebar collapsed={collapsed} counts={counts} />
      <div className={`stage ${inspector ? "stage--inspecting" : ""}`}>
        <main className="workspace" id="main-content" tabIndex={-1}>
          {children}
        </main>
        {inspector}
      </div>
      <ActionError />
      <StatusBar completed={counts.completed} failed={counts.failed} />
    </div>
  );
}
