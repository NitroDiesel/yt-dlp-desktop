// Waits until every GitHub Actions job of the given pull requests or commits is
// done, with one request per poll however many are given.
//
//   node scripts/ci-wait.mjs 109 110        pull requests
//   node scripts/ci-wait.mjs main ff7e787   branches or commits
//   node scripts/ci-wait.mjs v1.2.2         the Release workflow of a version tag
//   node scripts/ci-wait.mjs --status 109   print once and exit
//
// A job that GitHub cancelled because no runner was free is started again.
// Exit codes: 0 all passed, 1 a job failed or time ran out, 2 bad input,
// 3 still running (--status only).
import { execFile } from "node:child_process";
import { setTimeout as sleep } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import { promisify } from "node:util";

const POLL_MS = 20_000;
const TIMEOUT_MS = 90 * 60_000;
const GH_TIMEOUT_MS = 60_000;
const MAX_RERUNS = 5;
/** How long a new commit's workflows may take to start. */
const NO_CHECKS_MS = 2 * 60_000;
/** Workflows start separately, so a commit counts as done only this long after its last job. */
const SETTLE_MS = 30_000;

/** The exit code gh documents for a command that needs a login. */
const GH_NEEDS_LOGIN = 4;
const PASSED = new Set(["SUCCESS", "NEUTRAL", "SKIPPED"]);
/** A release needs every one of these jobs to have succeeded on main. CI also has jobs that only pull requests run. */
const REQUIRED = { CI: ["frontend", "security", "native"], "Package smoke": ["package"] };
const COMMIT = `... on Commit { oid statusCheckRollup { contexts(first: 100) { nodes { ... on CheckRun {
  name status conclusion completedAt detailsUrl steps(first: 1) { totalCount } annotations(first: 10) { nodes { message } }
  checkSuite { status workflowRun { databaseId workflow { name } } }
} } } } }`;

/** One query for all targets. A number is a pull request, anything else a commit. */
export function buildQuery(targets) {
  const fields = targets.map((target, index) =>
    /^#?\d{1,6}$/.test(target)
      ? `t${index}: pullRequest(number: ${target.replace("#", "")}) { commits(last: 1) { nodes { commit { ${COMMIT} } } } }`
      : `t${index}: object(expression: ${JSON.stringify(`${target}^{commit}`)}) { ${COMMIT} }`,
  );
  return `query($owner: String!, $repo: String!) { repository(owner: $owner, name: $repo) { ${fields.join("\n")} } }`;
}

/** The commit of each target, or null for one that doesn't exist. */
export function readCommits(targets, repository) {
  return targets.map((_, index) => {
    const found = repository[`t${index}`];
    return found?.commits?.nodes[0]?.commit ?? (found?.oid ? found : null);
  });
}

/**
 * A version tag names a commit whose other workflows are long done, so only its
 * Release run counts. On main, dependency update runs land on the same commit and
 * say nothing about it.
 */
function workflowsOf(target) {
  if (target === "main") return Object.keys(REQUIRED);
  return /^v\d+\.\d+\.\d+$/.test(target) ? ["Release"] : undefined;
}

/**
 * Sums up a target's checks. `rerun` lists finished workflow runs whose only problem is jobs that
 * never got a runner. GitHub cancels those with an annotation that a job cancelled by a person lacks.
 */
export function judge(commit, target, now = Date.now()) {
  const workflows = workflowsOf(target);
  // Apps outside Actions, such as review bots, can stay pending forever.
  const checks = (commit.statusCheckRollup?.contexts.nodes ?? []).filter((check) => {
    const run = check.checkSuite?.workflowRun;
    return run && (!workflows || workflows.includes(run.workflow.name));
  });
  const runs = new Map();
  for (const check of checks) {
    const id = check.checkSuite.workflowRun.databaseId;
    runs.set(id, [...(runs.get(id) ?? []), check]);
  }
  // GitHub files checks made by actions under any workflow. Only real jobs link to a job.
  // A matrix job is named after its job and values, such as "native (macos-15, ...)".
  const required = (check) =>
    target === "main" &&
    REQUIRED[check.checkSuite.workflowRun.workflow.name]?.includes(check.name.split(" (")[0]) &&
    check.detailsUrl?.includes("/job/");
  const bad = (check) =>
    check.status === "COMPLETED" &&
    (required(check) ? check.conclusion !== "SUCCESS" : !PASSED.has(check.conclusion));
  const neverStarted = (check) =>
    check.conclusion === "CANCELLED" &&
    check.steps?.totalCount === 0 &&
    check.annotations?.nodes?.some((note) => note?.message?.startsWith("The job was not acquired by Runner"));
  const rerun = [...runs]
    .filter(([, jobs]) => {
      const failed = jobs.filter(bad);
      return (
        failed.length > 0 &&
        failed.every(neverStarted) &&
        jobs.every((job) => job.checkSuite.status === "COMPLETED")
      );
    })
    .map(([id]) => id);
  const failed = checks.filter((check) => bad(check) && !neverStarted(check)).map((check) => check.name);
  const noRunner = checks.filter((check) => bad(check) && neverStarted(check)).map((check) => check.name);
  const pending = checks.filter((check) => check.status !== "COMPLETED").map((check) => check.name);
  const missing =
    target === "main"
      ? Object.keys(REQUIRED).filter(
          (name) => !checks.some((check) => required(check) && check.checkSuite.workflowRun.workflow.name === name),
        )
      : [];
  // Between two dependent jobs every check is done but the workflow is not.
  const running =
    pending.length > 0 || checks.some((check) => check.checkSuite.status !== "COMPLETED");
  const last = Math.max(0, ...checks.map((check) => Date.parse(check.completedAt ?? "") || 0));
  return { total: checks.length, failed, noRunner, pending, missing, rerun, running, settled: now - last > SETTLE_MS };
}

export function describe(target, commit, result) {
  const parts = [
    result.failed.length && `failed: ${result.failed.join("; ")}`,
    result.noRunner.length && `no runner: ${result.noRunner.join("; ")}`,
    result.pending.length && `waiting: ${result.pending.join("; ")}`,
    result.missing.length && `not started: ${result.missing.join("; ")}`,
  ].filter(Boolean);
  const summary =
    result.total === 0 ? "no checks yet" : result.running ? "running" : `${result.total} checks passed`;
  return `${target} ${commit.oid.slice(0, 7)}  ${parts.join("  ") || summary}`;
}

const exec = promisify(execFile);
/** Runs gh, stopping it at the deadline or after GH_TIMEOUT_MS. A timeout of 0 would mean none. */
async function gh(deadline, ...args) {
  const timeout = Math.max(1, Math.min(GH_TIMEOUT_MS, deadline - Date.now()));
  return (await exec("gh", args, { maxBuffer: 32 * 1024 * 1024, timeout })).stdout;
}

async function load(targets, deadline) {
  const args = ["api", "graphql", "-F", "owner={owner}", "-F", "repo={repo}", "-f", `query=${buildQuery(targets)}`];
  let output;
  try {
    output = await gh(deadline, ...args);
  } catch (error) {
    // gh exits with an error for an unknown pull request but still prints the rest.
    if (!error.stdout?.includes('"repository"')) throw error;
    output = error.stdout;
  }
  return readCommits(targets, JSON.parse(output).data.repository);
}

export async function main(args) {
  const once = args.includes("--status");
  const targets = args.filter((arg) => arg !== "--status");
  if (targets.length === 0 || targets.some((target) => target.startsWith("-"))) {
    console.error("Usage: node scripts/ci-wait.mjs [--status] <pull request, branch, tag or commit>...");
    return 2;
  }
  const started = Date.now();
  const deadline = started + TIMEOUT_MS;
  const pause = () => sleep(Math.max(0, Math.min(POLL_MS, deadline - Date.now())));
  const reruns = new Map();
  let shown = "";
  while (Date.now() < deadline) {
    let commits;
    try {
      commits = await load(targets, deadline);
    } catch (error) {
      if (error.code === GH_NEEDS_LOGIN) {
        console.error("GitHub CLI isn't signed in. Run `gh auth login`, then try again.");
        return 2;
      }
      if (once) throw error;
      console.log(`GitHub did not answer, trying again: ${String(error.message).split("\n")[0]}`);
      await pause();
      continue;
    }
    const unknown = targets.filter((_, index) => !commits[index]);
    if (unknown.length > 0) {
      console.error(`Not found on GitHub: ${unknown.join(", ")}`);
      return 2;
    }
    const results = commits.map((commit, index) => judge(commit, targets[index]));
    const report = targets.map((target, index) => describe(target, commits[index], results[index])).join("\n");
    if (report !== shown) console.log(`${new Date().toLocaleTimeString()}\n${(shown = report)}`);

    const failed = results.some((result) => result.failed.length > 0);
    const absent = results.some((result) => result.total === 0 || result.missing.length > 0);
    const running = absent || results.some((result) => result.running);
    if (once) return failed || results.some((result) => result.noRunner.length > 0) ? 1 : running ? 3 : 0;

    const again = [...new Set(results.flatMap((result) => result.rerun))];
    for (const id of again) {
      if (Date.now() >= deadline) break;
      const count = (reruns.get(id) ?? 0) + 1;
      if (count > MAX_RERUNS) {
        console.error(`Run ${id} got no runner ${MAX_RERUNS} times in a row.`);
        return 1;
      }
      reruns.set(id, count);
      console.log(`Run ${id} got no runner, starting it again (${count} of ${MAX_RERUNS})`);
      try {
        await gh(deadline, "run", "rerun", String(id), "--failed");
      } catch (error) {
        // Someone else may have started it again already. The next poll shows.
        console.log(`Could not start run ${id} again: ${error.stderr?.trim() || error.message}`);
      }
    }
    if (again.length === 0 && !running && results.every((result) => result.settled)) return failed ? 1 : 0;
    if (absent && Date.now() - started > NO_CHECKS_MS) {
      console.error("Some checks never started. Is there a workflow for this commit?");
      return 1;
    }
    await pause();
  }
  console.error("Timed out.");
  return 1;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  process.exitCode = await main(process.argv.slice(2));
}
