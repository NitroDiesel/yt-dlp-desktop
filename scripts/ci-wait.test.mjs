import { describe, expect, it } from "vitest";
import { buildQuery, judge, readCommits, workflowOf } from "./ci-wait.mjs";

const NOW = Date.parse("2026-12-26T12:00:00Z");

function check(name, conclusion, { run = 1, steps = 5, suite = "COMPLETED", workflow = "CI", at = "2026-12-26T11:00:00Z" } = {}) {
  return {
    name,
    status: conclusion ? "COMPLETED" : "QUEUED",
    conclusion,
    completedAt: conclusion ? at : null,
    steps: { totalCount: steps },
    checkSuite: { status: suite, workflowRun: run ? { databaseId: run, workflow: { name: workflow } } : null },
  };
}
const verdict = (...nodes) => judge({ oid: "a", statusCheckRollup: { contexts: { nodes } } }, undefined, NOW);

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
    const result = verdict(check("a", "SUCCESS"), check("mac", "CANCELLED", { steps: 0 }));
    expect(result).toMatchObject({ failed: [], noRunner: ["mac"], rerun: [1] });
  });

  it("does not re-run real failures, jobs cancelled midway or unfinished runs", () => {
    const noRunner = check("mac", "CANCELLED", { steps: 0 });
    expect(verdict(noRunner, check("a", "FAILURE")).rerun).toEqual([]);
    expect(verdict(noRunner, check("a", "FAILURE")).failed).toEqual(["a"]);
    expect(verdict(noRunner, check("a", "CANCELLED")).rerun).toEqual([]);
    expect(verdict(check("mac", "CANCELLED", { steps: 0, suite: "IN_PROGRESS" })).rerun).toEqual([]);
  });

  it("counts only the Release workflow for a version tag", () => {
    const commit = { oid: "a", statusCheckRollup: { contexts: { nodes: [check("native", "SUCCESS")] } } };
    expect(judge(commit, workflowOf("v1.2.2"), NOW).total).toBe(0);
    expect(judge(commit, workflowOf("main"), NOW).total).toBe(1);
  });

  it("keeps waiting between dependent jobs and right after the last one", () => {
    expect(verdict(check("package", "SUCCESS", { suite: "IN_PROGRESS" })).running).toBe(true);
    expect(verdict(check("a", "SUCCESS", { at: "2026-12-26T11:59:50Z" })).settled).toBe(false);
  });
});
