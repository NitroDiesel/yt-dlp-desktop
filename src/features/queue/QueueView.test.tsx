import { act, fireEvent, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { useAppStore } from "../../app/store";
import { AppShell } from "../../components/AppShell";
import type { DownloadJob } from "../../types/contracts";
import { QueueView } from "./QueueView";

function download(id: string, status: DownloadJob["status"], minute: number): DownloadJob {
  return {
    id,
    request: {
      url: `https://example.com/watch?v=${id}`,
      destination: "D:\\Downloads",
      filenameTemplate: "%(title)s.%(ext)s",
      isPlaylist: false,
      options: { mode: "video" } as DownloadJob["request"]["options"],
    },
    title: `Video ${id}`,
    status,
    progress: {},
    createdAt: `2026-10-30T00:0${minute}:00Z`,
    finishedAt: `2026-10-30T00:0${minute}:00Z`,
    outputPath: status === "completed" ? `D:\\Downloads\\${id}.mp4` : undefined,
    diagnostics: [],
  };
}

describe("Selecting downloads in the list", () => {
  beforeEach(() => {
    useAppStore.setState({
      filter: "all",
      settingsOpen: false,
      newDownloadOpen: false,
      queue: [download("live", "downloading", 9)],
      history: [download("a", "completed", 1), download("b", "failed", 2)],
      inspector: null,
      picked: [],
      removing: undefined,
    });
  });

  it("selects every row with Select all and asks once to remove them", async () => {
    const user = userEvent.setup();
    render(<QueueView />);

    await user.click(screen.getByRole("button", { name: "Select all" }));
    const toolbar = screen.getByRole("toolbar", { name: "Selected downloads" });
    expect(toolbar).toHaveTextContent("3 selected");

    await user.click(within(toolbar).getByRole("button", { name: "Remove" }));
    expect(useAppStore.getState().removing).toEqual({ jobIds: ["b", "a"], skipped: 1 });

    await user.click(screen.getByRole("button", { name: "Deselect" }));
    expect(useAppStore.getState().picked).toEqual([]);
    expect(screen.getByRole("button", { name: "Select all" })).toBeVisible();
  });

  it("acts only on picked rows the filter still shows", () => {
    useAppStore.setState({
      filter: "downloading",
      queue: [download("a", "queued", 1), download("b", "queued", 2)],
      history: [],
    });
    render(
      <AppShell>
        <QueueView />
      </AppShell>,
    );
    act(() => useAppStore.getState().pickAll());
    act(() => useAppStore.getState().updateJob(download("a", "completed", 1)));
    expect(screen.getByRole("toolbar")).toHaveTextContent("1 selected");
    expect(screen.getByRole("button", { name: /^Video b,/ })).toHaveAttribute("aria-pressed", "true");

    // Only b is left, and it goes at once; a must not be asked about.
    const removeJobs = vi.fn().mockResolvedValue(undefined);
    useAppStore.setState({ removeJobs });
    fireEvent.keyDown(window, { key: "Delete" });
    expect(removeJobs).toHaveBeenCalledWith(["b"]);
    expect(useAppStore.getState().removing).toBeUndefined();

    // With no visible pick left, Escape closes the details instead.
    act(() => {
      useAppStore.setState({ inspector: { kind: "job", id: "a" } });
      useAppStore.getState().updateJob(download("b", "completed", 2));
    });
    fireEvent.keyDown(window, { key: "Escape" });
    expect(useAppStore.getState().inspector).toBeNull();
  });

  it("shows why pausing the queue failed", async () => {
    const user = userEvent.setup();
    useAppStore.setState({ setPaused: vi.fn().mockRejectedValue("Local data is locked") });
    render(
      <AppShell>
        <QueueView />
      </AppShell>,
    );

    await user.click(screen.getByRole("button", { name: "Pause queue" }));
    expect(screen.getByRole("alert")).toHaveTextContent(
      "Couldn't pause the queue. Local data is locked.",
    );
  });

  it("keeps queue order and updates both counts when a picked download finishes", () => {
    useAppStore.setState({
      filter: "downloading",
      queue: [
        download("z", "queued", 1),
        download("live", "downloading", 2),
        download("a", "completed", 1),
      ],
      picked: ["live", "a"],
    });
    render(
      <AppShell>
        <QueueView />
      </AppShell>,
    );
    const list = screen.getByRole("list", { name: "Downloading" });
    expect(list).toHaveTextContent(/Video z.*Video live/);
    expect(screen.getByRole("toolbar")).toHaveTextContent("1 selected");

    act(() => useAppStore.getState().updateJob(download("live", "completed", 3)));
    expect(screen.queryByRole("toolbar")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Completed, 2" })).toBeVisible();
    expect(screen.getByText("Completed 2")).toBeVisible();
    expect(list).not.toHaveTextContent("Video live");
  });

  it("adds rows with Ctrl-click", async () => {
    const user = userEvent.setup();
    render(<QueueView />);

    await user.click(screen.getByRole("button", { name: /^Video a,/ }));
    await user.keyboard("{Control>}");
    await user.click(screen.getByRole("button", { name: /^Video b,/ }));
    await user.keyboard("{/Control}");

    expect(screen.getByRole("toolbar")).toHaveTextContent("2 selected");
  });

  it("supports Ctrl+A, Delete, and Escape outside text fields", () => {
    const requestRemove = vi.fn();
    useAppStore.setState({ requestRemove });
    render(
      <AppShell>
        <QueueView />
      </AppShell>,
    );

    fireEvent.keyDown(window, { key: "a", ctrlKey: true });
    expect(useAppStore.getState().picked).toEqual(["live", "b", "a"]);

    fireEvent.keyDown(window, { key: "Delete" });
    expect(requestRemove).toHaveBeenCalledWith(["live", "b", "a"]);

    fireEvent.keyDown(window, { key: "Escape" });
    expect(useAppStore.getState().picked).toEqual([]);
  });
});
