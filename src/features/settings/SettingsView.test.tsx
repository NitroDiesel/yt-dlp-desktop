import { act, fireEvent, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { useAppStore } from "../../app/store";
import { chooseOption } from "../../test/select";
import type { AppSettings, DependencyInfo } from "../../types/contracts";
import { SettingsView } from "./SettingsView";

const dialogMocks = vi.hoisted(() => ({ open: vi.fn(), confirm: vi.fn() }));
vi.mock("@tauri-apps/plugin-dialog", () => dialogMocks);

const settings: AppSettings = {
  downloadDirectory: "C:\\Downloads",
  filenameTemplate: "%(title)s.%(ext)s",
  defaultMode: "video",
  defaultQuality: "best",
  queueConcurrency: 1,
  theme: "system",
  accent: "blue",
  autoUpdateEngine: true,
  autoUpdateApp: true,
  reducedMotion: false,
  retries: 10,
  fragmentRetries: 10,
};

const dependencies: DependencyInfo[] = [
  {
    kind: "yt_dlp",
    status: "available",
    source: "bundled",
    path: "C:\\Program Files\\yt-dlp Desktop\\yt-dlp.exe",
    message:
      "The bundled tool is ready. Its version response took longer than expected.",
  },
  {
    kind: "ffmpeg",
    status: "available",
    source: "bundled",
    path: "C:\\Program Files\\yt-dlp Desktop\\ffmpeg.exe",
    version: "8.0",
  },
  {
    kind: "ffprobe",
    status: "available",
    source: "bundled",
    path: "C:\\Program Files\\yt-dlp Desktop\\ffprobe.exe",
    version: "8.0",
  },
  {
    kind: "javascript_runtime",
    status: "available",
    source: "bundled",
    path: "C:\\Program Files\\yt-dlp Desktop\\deno.exe",
    version: "2.4.3",
  },
];

describe("SettingsView", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    useAppStore.setState({
      settings,
      dependencies,
      hardwareAcceleration: {
        status: "driver_or_gpu_missing",
        message: "Software downloads remain available.",
        encoders: [],
      },
      saveSettings: vi.fn(),
      refreshEngineStatus: vi.fn(),
      settingsSection: "downloads",
      settingsOpen: true,
      appUpdate: undefined,
    });
  });

  const openSection = (user: ReturnType<typeof userEvent.setup>, name: string) =>
    user.click(
      within(screen.getByRole("navigation", { name: "Settings sections" })).getByRole("button", { name }),
    );

  it("keeps bundled tools ready without asking the user to choose them", async () => {
    const user = userEvent.setup();
    render(<SettingsView />);
    await openSection(user, "Download engine");

    expect(
      screen.getByText(
        "The bundled tool is ready. Its version response took longer than expected.",
      ),
    ).toBeVisible();
    expect(
      screen.queryByRole("button", { name: /^Choose$/ }),
    ).not.toBeInTheDocument();
    const replacementButtons = screen.getAllByRole("button", {
      name: "Select replacement",
    });
    expect(replacementButtons).toHaveLength(3);
    replacementButtons.forEach((button) => expect(button).not.toBeVisible());

    await user.click(screen.getByText("Custom tool overrides"));
    replacementButtons.forEach((button) => expect(button).toBeVisible());
  });

  it("uses a newly chosen default even after remembering a per-download folder", async () => {
    const user = userEvent.setup();
    useAppStore.setState({ settings: { ...settings, lastDownloadDirectory: "D:\\Old" } });
    dialogMocks.open.mockResolvedValueOnce("D:\\New");
    render(<SettingsView />);
    await user.click(screen.getByText(settings.downloadDirectory));
    await user.click(screen.getByRole("button", { name: "Save changes" }));
    expect(useAppStore.getState().saveSettings).toHaveBeenCalledWith({
      ...settings,
      downloadDirectory: "D:\\New",
      lastDownloadDirectory: null,
    });
  });

  it("keeps the saved state when reselecting the default without an override", async () => {
    const user = userEvent.setup();
    useAppStore.setState({ settings: { ...settings, lastDownloadDirectory: null } });
    dialogMocks.open.mockResolvedValueOnce(settings.downloadDirectory);
    render(<SettingsView />);
    await user.click(screen.getByText(settings.downloadDirectory));
    expect(screen.queryByRole("button", { name: "Save changes" })).not.toBeInTheDocument();
  });

  it("keeps edits when the Windows discard prompt fails to open", async () => {
    const user = userEvent.setup();
    dialogMocks.confirm.mockRejectedValueOnce(new Error("Dialog unavailable"));
    render(<SettingsView />);
    await user.type(screen.getByLabelText("Filename template"), "x");
    await user.click(screen.getByRole("button", { name: "Close settings" }));
    expect(useAppStore.getState().settingsOpen).toBe(true);
    expect(screen.getByLabelText("Filename template")).toHaveValue(settings.filenameTemplate + "x");
  });

  it("saves edits only when asked and can discard them", async () => {
    const user = userEvent.setup();
    const saveSettings = vi.fn().mockResolvedValue(undefined);
    useAppStore.setState({ saveSettings });
    render(<SettingsView />);

    expect(
      screen.queryByRole("region", { name: "Unsaved changes" }),
    ).not.toBeInTheDocument();
    await chooseOption(user, screen.getByLabelText("Downloads at once"), "3");
    expect(screen.getByRole("region", { name: "Unsaved changes" })).toBeVisible();

    await user.click(screen.getByRole("button", { name: "Discard" }));
    expect(screen.getByLabelText("Downloads at once")).toHaveAttribute("data-value", "1");
    expect(
      screen.queryByRole("region", { name: "Unsaved changes" }),
    ).not.toBeInTheDocument();

    await openSection(user, "Appearance");
    await chooseOption(user, screen.getByLabelText("Theme"), "dark");
    await user.click(screen.getByRole("button", { name: "Save changes" }));
    expect(saveSettings).toHaveBeenCalledWith(
      expect.objectContaining({ theme: "dark" }),
    );
  });

  const known = (version: string): DependencyInfo[] => [
    { ...dependencies[0], version, message: undefined },
    ...dependencies.slice(1),
  ];

  it.each([
    ["an older version", known("2026.07.04"), "Updated yt-dlp to 2026.08.19."],
    ["the same version", known("2026.08.19"), "yt-dlp 2026.08.19 is the latest version."],
    ["a check still running", undefined, "yt-dlp 2026.08.19 is ready."],
    ["a failed check", [], "yt-dlp 2026.08.19 is ready."],
    ["no reported version", dependencies, "yt-dlp 2026.08.19 is ready."],
  ])("updates yt-dlp on request and reports the result after %s", async (_, before, message) => {
    const user = userEvent.setup();
    // The list on screen can still be old when a newer check has overtaken this one.
    const updateEngine = vi.fn().mockResolvedValue(known("2026.08.19"));
    useAppStore.setState({ dependencies: before, updateEngine });
    render(<SettingsView />);
    await openSection(user, "Download engine");

    await user.click(screen.getByRole("button", { name: "Update now" }));

    expect(updateEngine).toHaveBeenCalledOnce();
    expect(screen.getByText(message)).toBeVisible();
    act(() => useAppStore.setState({
      dependencies: [{ ...known("2026.08.19")[0], source: "managed" }],
    }));
    expect(screen.getByText("Updated")).toBeVisible();
  });

  it.each([
    ["has no version", dependencies],
    ["failed", []],
    ["found a newly chosen custom tool", [{ ...known("2026.09.01")[0], source: "custom" as const }]],
  ])("doesn't claim a yt-dlp update when the check after it %s", async (_, after) => {
    const user = userEvent.setup();
    useAppStore.setState({
      dependencies: known("2026.07.04"),
      updateEngine: vi.fn().mockResolvedValue(after),
    });
    render(<SettingsView />);
    await openSection(user, "Download engine");
    await user.click(screen.getByRole("button", { name: "Update now" }));
    expect(screen.getByRole("alert")).toHaveTextContent("Could not verify the updated version");
  });

  it("explains a failed yt-dlp update and keeps the automatic setting editable", async () => {
    const user = userEvent.setup();
    const saveSettings = vi.fn().mockResolvedValue(undefined);
    const updateEngine = vi.fn().mockRejectedValue("yt-dlp could not update: no internet");
    useAppStore.setState({ saveSettings, updateEngine });
    render(<SettingsView />);
    await openSection(user, "Download engine");

    await user.click(screen.getByRole("button", { name: "Update now" }));
    expect(screen.getByRole("alert")).toHaveTextContent("no internet");

    await user.click(screen.getByRole("switch", { name: "Keep yt-dlp up to date" }));
    await user.click(screen.getByRole("button", { name: "Save changes" }));
    expect(saveSettings).toHaveBeenCalledWith(expect.objectContaining({ autoUpdateEngine: false }));
  });

  it("saves the accent color picked from the swatches", async () => {
    const user = userEvent.setup();
    const saveSettings = vi.fn().mockResolvedValue(undefined);
    useAppStore.setState({ saveSettings });
    render(<SettingsView />);
    await openSection(user, "Appearance");

    const accents = screen.getByRole("radiogroup", { name: "Accent color" });
    expect(screen.getByRole("radio", { name: "Blue" })).toBeChecked();
    await user.click(screen.getByRole("radio", { name: "Violet" }));
    expect(screen.getByRole("radio", { name: "Violet" })).toBeChecked();
    expect(accents).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    expect(saveSettings).toHaveBeenCalledWith(expect.objectContaining({ accent: "violet" }));
  });

  it("saves network options chosen from controls", async () => {
    const user = userEvent.setup();
    const saveSettings = vi.fn().mockResolvedValue(undefined);
    useAppStore.setState({ saveSettings });
    render(<SettingsView />);
    await openSection(user, "Network");

    await chooseOption(user, screen.getByLabelText("Browser impersonation"), "chrome");
    await chooseOption(user, screen.getByLabelText("Region bypass"), "country");
    await user.clear(screen.getByLabelText("Country code"));
    await user.type(screen.getByLabelText("Country code"), "jp");
    await chooseOption(user, screen.getByLabelText("IP version"), "ipv4");
    await openSection(user, "Downloads");
    await user.click(screen.getByRole("switch", { name: "Date files by download time" }));
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    expect(saveSettings).toHaveBeenCalledWith(
      expect.objectContaining({
        impersonate: "chrome",
        geoBypass: "JP",
        ipVersion: "ipv4",
        useDownloadTime: true,
      }),
    );
  });

  it("finds a section by the settings inside it", async () => {
    const user = userEvent.setup();
    render(<SettingsView />);

    await user.type(screen.getByRole("searchbox", { name: "Search settings" }), "proxy");

    const nav = screen.getByRole("navigation", { name: "Settings sections" });
    expect(within(nav).getAllByRole("button").map((button) => button.textContent)).toEqual(["Network"]);
    // The matching section opens, so the result is on screen right away.
    expect(screen.getByLabelText("Proxy")).toBeVisible();
  });

  it("checks for an app update and saves the automatic update choice", async () => {
    const user = userEvent.setup();
    const saveSettings = vi.fn().mockResolvedValue(undefined);
    const checkAppUpdate = vi.fn(async () => {
      useAppStore.setState({ appUpdate: { version: "1.2.0", installing: false } });
      return { version: "1.2.0", currentVersion: "1.1.0" };
    });
    const installAppUpdate = vi.fn().mockResolvedValue(undefined);
    useAppStore.setState({ saveSettings, checkAppUpdate, installAppUpdate });
    render(<SettingsView />);
    await openSection(user, "Updates");

    await user.click(screen.getByRole("button", { name: "Check for updates" }));
    expect(screen.getByRole("status")).toHaveTextContent("Version 1.2.0 is available.");
    await user.click(screen.getByRole("button", { name: "Restart and update" }));
    expect(installAppUpdate).toHaveBeenCalledOnce();

    await user.click(screen.getByRole("switch", { name: "Update automatically" }));
    await user.click(screen.getByRole("button", { name: "Save changes" }));
    expect(saveSettings).toHaveBeenCalledWith(expect.objectContaining({ autoUpdateApp: false }));
  });

  it("offers to try a failed app update again", async () => {
    const user = userEvent.setup();
    const installAppUpdate = vi.fn().mockResolvedValue(undefined);
    useAppStore.setState({
      installAppUpdate,
      queue: [],
      appUpdate: { version: "1.3.0", installing: false, error: "The app update failed: timeout" },
    });
    render(<SettingsView />);
    await openSection(user, "Updates");

    expect(screen.getByRole("alert")).toHaveTextContent("timeout");
    expect(screen.getByRole("button", { name: "Check for updates" })).toBeEnabled();
    await user.click(screen.getByRole("button", { name: "Try again" }));
    expect(installAppUpdate).toHaveBeenCalledOnce();
  });

  it("says why settings couldn't be saved, and Discard clears it", async () => {
    const user = userEvent.setup();
    useAppStore.setState({ saveSettings: vi.fn().mockRejectedValue("Enter a valid proxy URL") });
    render(<SettingsView />);
    await user.type(screen.getByLabelText("Filename template"), "x");
    await user.click(screen.getByRole("button", { name: "Save changes" }));

    expect(screen.getByRole("alert")).toHaveTextContent(
      "Settings couldn't be saved. Enter a valid proxy URL.",
    );
    await user.click(screen.getByRole("button", { name: "Discard" }));
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(screen.queryByRole("region", { name: "Unsaved changes" })).not.toBeInTheDocument();
  });

  it("follows a dialog the browser closed by itself, but not past unsaved edits", async () => {
    const user = userEvent.setup();
    dialogMocks.confirm.mockResolvedValue(false);
    render(<SettingsView />);
    const dialog = screen.getByRole<HTMLDialogElement>("dialog");
    await user.type(screen.getByLabelText("Filename template"), "x");

    dialog.open = false;
    fireEvent(dialog, new Event("close"));
    expect(dialog.open).toBe(true);
    expect(dialogMocks.confirm).toHaveBeenCalledOnce();
    expect(useAppStore.getState().settingsOpen).toBe(true);

    await user.click(screen.getByRole("button", { name: "Discard" }));
    fireEvent(dialog, new Event("close"));
    expect(useAppStore.getState().settingsOpen).toBe(false);
  });

  it("returns focus to what opened it", () => {
    const page = (open: boolean) => (
      <>
        <button type="button">Open</button>
        {open && <SettingsView />}
      </>
    );
    const view = render(page(false));
    const opener = screen.getByRole("button", { name: "Open" });
    opener.focus();
    view.rerender(page(true));
    screen.getByLabelText("Search settings").focus();
    expect(opener).not.toHaveFocus();
    view.rerender(page(false));
    expect(opener).toHaveFocus();
  });

  it("closes from the close button", async () => {
    const user = userEvent.setup();
    render(<SettingsView />);

    await user.click(screen.getByRole("button", { name: "Close settings" }));
    expect(useAppStore.getState().settingsOpen).toBe(false);
  });
});
