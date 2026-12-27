import { execFile } from "node:child_process";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { buildQuery, describe as summarize, judge, main, readCommits } from "./ci-wait.mjs";

vi.mock("node:child_process", () => ({ execFile: vi.fn() }));
vi.mock("node:timers/promises", () => ({ setTimeout: async (ms) => vi.setSystemTime(Date.now() + ms) }));

const NOW = Date.parse("2026-12-26T12:00:00Z");

function check(name, conclusion, { run = 1, notes = [], suite = "COMPLETED", workflow = "CI", at = "2026-12-26T11:00:00Z" } = {}) {
  return {
    name,
    status: conclusion ? "COMPLETED" : "QUEUED",
    conclusion,
    completedAt: conclusion ? at : null,
    annotations: { nodes: notes.map((message) => ({ message })) },
    checkSuite: { status: suite, workflowRun: run ? { databaseId: run, workflow: { name: workflow } } : null },
  };
}
const NO_RUNNER = ["The job was not acquired by Runner of type hosted even after multiple attempts"];
const commitWith = (...nodes) => ({ oid: "a", statusCheckRollup: { contexts: { nodes } } });
const verdict = (...nodes) => judge(commitWith(...nodes), "109", NOW);

describe("ci-wait", () => {
  it("asks for pull requests and commits in one query", () => {
    const query = buildQuery(["109", "#110", "main", "ff7e787"]);
    expect(query).toContain("t0: pullRequest(number: 109)");
    expect(query).toContain("t1: pullRequest(number: 110)");
    expect(query).toContain('t2: object(expression: "main^{commit}")');
    expect(query).toContain('t3: object(expression: "ff7e787^{commit}")');
  });

  it("reports a commit GitHub doesn't know instead of waiting for it", () => {
    const known = { oid: "a", statusCheckRollup: null };
    const pull = { commits: { nodes: [{ commit: known }] } };
    expect(readCommits(["1", "main", "dead"], { t0: pull, t1: known, t2: null })).toEqual([known, known, null]);
  });

  it("passes when every job succeeded or was skipped, ignoring other apps", () => {
    const result = verdict(check("a", "SUCCESS"), check("b", "SKIPPED"), check("bot", null, { run: null }));
    expect(result).toMatchObject({ total: 2, failed: [], rerun: [], running: false, settled: true });
  });

  it("re-runs a finished run whose only problem is a job without a runner", () => {
    const result = verdict(check("a", "SUCCESS"), check("mac", "CANCELLED", { notes: NO_RUNNER }));
    expect(result).toMatchObject({ failed: [], noRunner: ["mac"], rerun: [1] });
  });

  it("does not re-run real failures, jobs cancelled by a person or unfinished runs", () => {
    const noRunner = check("mac", "CANCELLED", { notes: NO_RUNNER });
    expect(verdict(noRunner, check("a", "FAILURE")).rerun).toEqual([]);
    expect(verdict(noRunner, check("a", "FAILURE")).failed).toEqual(["a"]);
    expect(verdict(noRunner, check("a", "CANCELLED")).rerun).toEqual([]);
    expect(verdict(check("a", "CANCELLED"))).toMatchObject({ failed: ["a"], noRunner: [], rerun: [] });
    expect(verdict(check("mac", "CANCELLED", { notes: NO_RUNNER, suite: "IN_PROGRESS" })).rerun).toEqual([]);
  });

  it("counts only the Release workflow for a version tag", () => {
    const commit = commitWith(check("native", "SUCCESS"));
    expect(judge(commit, "v1.2.2", NOW).total).toBe(0);
    expect(judge(commit, "main", NOW).total).toBe(1);
  });

  it("keeps waiting between dependent jobs and right after the last one", () => {
    expect(verdict(check("package", "SUCCESS", { suite: "IN_PROGRESS" })).running).toBe(true);
    expect(verdict(check("a", "SUCCESS", { at: "2026-12-26T11:59:50Z" })).settled).toBe(false);
  });

  describe("main", () => {
    beforeEach(() => {
      vi.useFakeTimers({ toFake: ["Date"], now: NOW });
      vi.spyOn(console, "log").mockImplementation(() => {});
      vi.spyOn(console, "error").mockImplementation(() => {});
    });
    afterEach(() => {
      vi.useRealTimers();
      vi.restoreAllMocks();
      execFile.mockReset();
    });
    const answer = (...nodes) => ({ stdout: JSON.stringify({ data: { repository: { t0: commitWith(...nodes) } } }) });

    it("waits for Package smoke on main and fails when it never starts", async () => {
      const ci = check("native", "SUCCESS");
      const smoke = check("package", "SUCCESS", { run: 2, workflow: "Package smoke" });
      execFile.mockImplementation((_file, _args, _options, done) => done(null, answer(ci)));
      expect(await main(["--status", "main"])).toBe(3);
      expect(await main(["main"])).toBe(1);
      expect(summarize("main", commitWith(ci), judge(commitWith(ci), "main", NOW))).toContain("not started: Package smoke");

      execFile.mockImplementationOnce((_file, _args, _options, done) => done(null, answer(ci)));
      execFile.mockImplementation((_file, _args, _options, done) => done(null, answer(ci, smoke)));
      expect(await main(["main"])).toBe(0);
    });

    it("gives up after 90 minutes when gh stalls", async () => {
      execFile.mockImplementation((_file, _args, { timeout }, done) => {
        if (!timeout) return; // A stalled gh never answers.
        vi.setSystemTime(Date.now() + timeout);
        done(new Error("stalled"));
      });
      await expect(main(["dead"])).rejects.toThrow("stalled");
      expect(Date.now() - NOW).toBeLessThan(92 * 60_000);
    });

    it("carries on when someone else already re-ran the run", async () => {
      let polls = 0;
      execFile.mockImplementation((_file, args, _options, done) => {
        if (args[0] === "run") return done(new Error("already running"));
        done(null, answer(polls++ ? check("mac", "SUCCESS") : check("mac", "CANCELLED", { notes: NO_RUNNER })));
      });
      expect(await main(["dead"])).toBe(0);
      expect(execFile.mock.calls.filter(([, args]) => args[0] === "run")).toHaveLength(1);
    });
  });
});
