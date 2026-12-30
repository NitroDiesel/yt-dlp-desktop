import { act, fireEvent, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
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

describe("Scrolling a long downloads list", () => {
  const observers = new Map<Element, ResizeObserverCallback>();

  beforeEach(() => {
    vi.stubGlobal("ResizeObserver", class {
      constructor(private callback: ResizeObserverCallback) {}
      observe(element: Element) { observers.set(element, this.callback); }
      unobserve(element: Element) { observers.delete(element); }
      disconnect() { observers.clear(); }
    });
    useAppStore.setState({
      filter: "all",
      queue: Array.from({ length: 500 }, (_, i) => download(String(i), "queued", 1)),
      history: [download("done", "completed", 2)],
      picked: [],
      inspector: null,
    });
  });

  afterEach(() => {
    observers.clear();
    vi.unstubAllGlobals();
  });

  function renderList() {
    render(<QueueView />);
    const list = screen.getByRole("list");
    const table = list.parentElement!;
    const row = (index: number) => list.querySelector<HTMLElement>(`[aria-posinset="${index + 1}"]`);
    const scroll = (y: number) => fireEvent.scroll(table, { target: { scrollTop: y } });
    return { list, table, row, scroll };
  }

  it("keeps Tab neighbours and selects across unmounted rows", async () => {
    const user = userEvent.setup();
    const { list, row, scroll } = renderList();
    expect(list.children.length).toBeLessThan(60);
    expect(row(500)).toHaveAttribute("aria-setsize", "501");
    expect(row(250)).toBeNull();
    fireEvent.click(row(4)!.querySelector("button")!);
    const remove = within(row(4)!).getByRole("button", { name: "Remove" });
    act(() => remove.focus());
    scroll(250 * 61);
    expect(remove).toHaveFocus();
    expect(row(3)).toBeInTheDocument();
    await user.tab();
    expect(row(5)!.querySelector("button")).toHaveFocus();
    await user.tab({ shift: true });
    expect(remove).toHaveFocus();
    fireEvent.click(row(250)!.querySelector("button")!, { shiftKey: true });
    expect(screen.getByRole("toolbar")).toHaveTextContent("247 selected");
    expect(row(125)).toBeNull();
    scroll(125 * 61);
    expect(row(125)!.querySelector("button")).toHaveAttribute("aria-pressed", "true");
    fireEvent.click(screen.getByRole("button", { name: "Select all" }));
    expect(screen.getByRole("toolbar")).toHaveTextContent("501 selected");
    act(() => useAppStore.getState().showDownloads("completed"));
    expect(list.children).toHaveLength(1);
    expect(list).toHaveTextContent("Video done");
  });

  it("offers a screen reader the rows that are not built, outside the Tab order", () => {
    // Building 500 rows here can pass the test timeout on a busy machine.
    useAppStore.setState(({ queue }) => ({ queue: queue.slice(0, 100) }));
    const { list, row } = renderList();
    const showAll = screen.getByRole("button", { name: "Show all 101 downloads" });
    expect(showAll).toHaveAttribute("tabindex", "-1");
    fireEvent.click(showAll);
    expect(list.querySelectorAll(".job-row")).toHaveLength(101);
    expect(list.children).toHaveLength(101);
    expect(row(0)!.querySelector("button")).toHaveFocus();
    expect(showAll).not.toBeInTheDocument();
  });

  it("keeps the rows being read when many downloads above them are removed", () => {
    const { row, scroll } = renderList();
    scroll(250 * 61);
    const reading = row(252)!;
    expect(reading).toHaveTextContent("Video 252");
    act(() => useAppStore.setState(({ queue }) => ({ queue: queue.slice(100) })));
    expect(row(152)).toBe(reading);
    // The place it left is still filled, for browsers that don't adjust the scroll.
    expect(row(252)).toHaveTextContent("Video 352");
  });

  it("retains surviving visible rows when the start of a scroll step is removed", () => {
    const { row, scroll } = renderList();
    // The viewport starts at 254, but the scroll handler rounds down to 250.
    scroll(254 * 61);
    const reading = row(254)!;
    const following = row(255)!;
    expect(reading).toHaveTextContent("Video 254");
    act(() => useAppStore.setState(({ queue }) => ({ queue: queue.slice(251) })));
    expect(row(3)).toBe(reading);
    expect(row(4)).toBe(following);
    scroll(180 * 61);
    expect(row(3)).toBeNull();
  });

  it("preserves measured heights in gaps and fills a resized viewport", () => {
    const { list, table, row, scroll } = renderList();
    function resize(target: HTMLElement, blockSize: number) {
      const entry = { target, borderBoxSize: [{ blockSize }] } as unknown as ResizeObserverEntry;
      act(() => observers.get(target)!([entry], {} as ResizeObserver));
    }
    resize(row(3)!, 105);
    scroll(250 * 61 + 44);
    expect(row(3)).toBeNull();
    const gap = list.querySelector<HTMLElement>('[role="presentation"]')!;
    const skipped = Number(gap.nextElementSibling!.getAttribute("aria-posinset")) - 2;
    expect(gap.style.height).toBe(`${skipped * 61 + 44}px`);
    // Without this, WebKit jumps back when scrolling past the middle of the list.
    expect(table.querySelector<HTMLElement>(".job-list__extent")!.style.height).toBe(`${501 * 61 + 44}px`);
    // Its own size must not change, or Chromium stops keeping the rows in view in place.
    expect(list).not.toHaveAttribute("style");
    expect(row(280)).toBeNull();
    Object.defineProperty(table, "clientHeight", { value: 2000 });
    resize(table, 2000);
    expect(row(280)).toHaveTextContent("Video 280");
    scroll(500 * 61);
    expect(row(480)).toBeInTheDocument();
    expect(row(500)).toHaveTextContent("Video done");
  });
});
