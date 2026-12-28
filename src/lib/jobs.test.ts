// @vitest-environment node

import { describe, expect, it } from "vitest";
import type { DownloadJob, JobStatus } from "../types/contracts";
import { countDownloads, linkFromText, mergeDownloads, removableFiles, visibleDownloads } from "./jobs";

function job(id: string, status: JobStatus, finishedAt?: string): DownloadJob {
  return {
    id,
    status,
    finishedAt,
    createdAt: "2026-09-01T00:00:00Z",
    progress: {},
    diagnostics: [],
    request: {
      url: "https://example.com/v",
      destination: "/downloads",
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
  };
}

describe("downloads list", () => {
  it("lists running work first in queue order, then finished work newest first, once each", () => {
    const old = job("old", "completed", "2026-09-01T10:00:00Z");
    const recent = job("recent", "failed", "2026-09-03T10:00:00Z");
    const queue = [job("waiting", "queued"), recent, job("running", "downloading")];
    const history = [recent, old];

    expect(mergeDownloads(queue, history).map((item) => item.id)).toEqual([
      "waiting",
      "running",
      "recent",
      "old",
    ]);
    expect(countDownloads(queue, history)).toEqual({
      all: 4,
      downloading: 2,
      completed: 1,
      stopped: 1,
      failed: 1,
    });
  });

  it("shows a filter's rows newest first and ignores a job's older history entry", () => {
    const queue = [
      job("live", "downloading"),
      job("retried", "completed", "2026-09-04T10:00:00Z"),
      job("older", "failed", "2026-09-01T10:00:00Z"),
    ];
    const history = [
      job("live", "failed", "2026-09-05T10:00:00Z"),
      job("retried", "failed", "2026-09-03T10:00:00Z"),
      job("newer", "cancelled", "2026-09-02T10:00:00Z"),
      job("done", "completed", "2026-09-01T10:00:00Z"),
    ];
    const ids = (filter: "stopped" | "completed") =>
      visibleDownloads(queue, history, filter).map((item) => item.id);

    expect(ids("stopped")).toEqual(["newer", "older"]);
    expect(ids("completed")).toEqual(["retried", "done"]);
  });

  it("counts only real failures as failed", () => {
    const history = [job("a", "failed"), job("b", "cancelled"), job("c", "interrupted")];
    expect(countDownloads([], history)).toMatchObject({ stopped: 3, failed: 1 });
  });

  it("lists each removable file once and keeps the ones other entries use", () => {
    const at = (id: string, outputPath: string, isPlaylist = false): DownloadJob => {
      const base = job(id, "completed");
      return { ...base, outputPath, request: { ...base.request, isPlaylist } };
    };
    const a = at("a", "D:\\V\\one.mp4");
    const b = at("b", "d:/v/ONE.mp4");
    const mix = at("mix", "D:\\V\\one.mp4", true);
    const other = at("other", "D:\\V\\two.mp4");

    expect(removableFiles([a, b, other], [], [a, b, other])).toEqual({
      files: [["a", "b"], ["other"]],
      kept: 0,
    });
    expect(removableFiles([a], [], [a, b])).toEqual({ files: [], kept: 1 });
    // Only the last entry deletes the file, so the playlist must not be last.
    expect(removableFiles([a, mix], [], [a, mix])).toEqual({ files: [["mix", "a"]], kept: 0 });
    const stopped = { ...job("stopped", "failed"), outputPath: a.outputPath };
    const sharing = [a, mix, b, stopped];
    expect(removableFiles(sharing, sharing, sharing)).toEqual({
      files: [["stopped", "mix", "a", "b"]],
      kept: 0,
    });
    // Case matters outside Windows.
    const lower = at("lower", "/v/one.mp4");
    const upper = at("upper", "/v/ONE.mp4");
    expect(removableFiles([lower], [], [lower, upper])).toEqual({ files: [["lower"]], kept: 0 });
  });

  it("finds a link inside pasted text", () => {
    expect(linkFromText("watch this https://youtu.be/abc?t=4 later")).toBe(
      "https://youtu.be/abc?t=4",
    );
    expect(linkFromText("not a link")).toBeUndefined();
  });
});
