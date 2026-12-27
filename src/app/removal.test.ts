import { clearMocks, mockIPC } from "@tauri-apps/api/mocks";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import type { DownloadJob, RemovalResult } from "../types/contracts";
import { useAppStore } from "./store";

type Outcome = RemovalResult["outcome"];

function job(id: string, status: DownloadJob["status"]): DownloadJob {
  return {
    id,
    request: { isPlaylist: false } as DownloadJob["request"],
    title: id,
    status,
    progress: {},
    createdAt: "2026-12-27T00:00:00Z",
    diagnostics: [],
  };
}

const reply = (ids: string[], outcome: Outcome = "removed"): RemovalResult[] =>
  ids.map((jobId) => ({ jobId, outcome }));

/** Goes through the real API layer: `batch` answers what Rust would. */
describe("Removing several downloads and keeping their files", () => {
  let calls: Array<[command: string, ids: string | string[]]>;
  let batch: (ids: string[]) => unknown;

  beforeEach(() => {
    calls = [];
    batch = (ids) => reply(ids);
    mockIPC((command, payload) => {
      const { jobId, jobIds } = payload as { jobId: string; jobIds: string[] };
      calls.push([command, jobIds ?? jobId]);
      return command === "remove_unstopped_jobs" ? batch(jobIds) : undefined;
    });
  });
  afterEach(clearMocks);

  /** Finished downloads are in both lists, as in the app. */
  function show(jobs: DownloadJob[]) {
    useAppStore.setState({
      queue: jobs,
      history: jobs.filter((item) => item.status === "completed" || item.status === "failed"),
      picked: jobs.map((item) => item.id),
      removing: { jobIds: jobs.map((item) => item.id), skipped: 0 },
      inspector: null,
      actionError: undefined,
    });
    return jobs.map((item) => item.id);
  }
  const remove = (ids: string[]) => useAppStore.getState().removeJobs(ids);
  const listed = () => {
    const { queue, history } = useAppStore.getState();
    return [...new Set([...queue, ...history].map((item) => item.id))];
  };
  const batches = () => calls.filter(([command]) => command === "remove_unstopped_jobs");

  it("sends completed and waiting ones together, and stopped ones on their own", async () => {
    const ids = show([job("done", "completed"), job("waiting", "queued"), job("failed", "failed"), job("live", "downloading")]);
    await remove([...ids, "done"]);

    expect(batches()).toEqual([["remove_unstopped_jobs", ["done", "waiting"]]]);
    expect(calls).toContainEqual(["remove_queue_job", "failed"]);
    expect(calls).toContainEqual(["remove_history_entry", "failed"]);
    expect(calls).toHaveLength(3);
    expect(listed()).toEqual(["live"]);
    expect(useAppStore.getState().actionError).toMatch(/has started, so it stays/);
  });

  it("keeps the single-download path for one download", async () => {
    show([job("done", "completed"), job("other", "completed")]);
    await remove(["done"]);
    expect(calls).toEqual([["remove_queue_job", "done"], ["remove_history_entry", "done"]]);
    expect(listed()).toEqual(["other"]);
  });

  it("drops only what the reply confirms, and a retry removes the rest", async () => {
    const ids = show(["removed", "missing", "running", "absent"].map((id) => job(id, "completed")));
    batch = () => [
      ...reply(["removed"]),
      ...reply(["missing"], "missing"),
      ...reply(["running"], "running"),
      ...reply(["never asked for"]),
    ];
    await expect(remove(ids)).rejects.toMatch(/^2 downloads couldn't be removed.*running/);

    expect(listed()).toEqual(["running", "absent"]);
    expect(useAppStore.getState().picked).toEqual(["running", "absent"]);
    expect(useAppStore.getState().removing).toEqual({ jobIds: ["running", "absent"], skipped: 0 });

    batch = (sent) => reply(sent);
    await remove(["running", "absent"]);
    expect(listed()).toEqual([]);
    expect(useAppStore.getState().removing).toBeUndefined();
  });

  it("removes a download that stopped meanwhile the usual way, from both lists", async () => {
    const ids = show([job("done", "completed"), job("waiting", "queued")]);
    batch = () => [...reply(["done"]), ...reply(["waiting"], "kept")];
    await remove(ids);
    expect(calls.slice(1)).toEqual([["remove_queue_job", "waiting"], ["remove_history_entry", "waiting"]]);
    expect(listed()).toEqual([]);
  });

  it("splits large selections, and a rejected part doesn't stop the others", async () => {
    const ids = show(Array.from({ length: 1201 }, (_, index) => job(`job-${index}`, "completed")));
    batch = (sent) => {
      if (sent.includes("job-500")) throw "Local data could not be accessed: locked";
      return reply(sent);
    };
    await expect(remove(ids)).rejects.toMatch(/^500 downloads couldn't be removed.*locked/);

    expect(batches().map(([, sent]) => sent.length)).toEqual([500, 500, 201]);
    expect(listed()).toEqual(ids.slice(500, 1000));

    batch = (sent) => reply(sent);
    await remove(ids.slice(500, 1000));
    expect(listed()).toEqual([]);
  });

  it.each([undefined, null, {}, [null]])("removes nothing on an unreadable reply (%j)", async (bad) => {
    const ids = show([job("a", "completed"), job("b", "queued")]);
    batch = () => bad;
    await expect(remove(ids)).rejects.toMatch(/^2 downloads couldn't be removed/);
    expect(listed()).toEqual(["a", "b"]);
  });
});
