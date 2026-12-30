// Checks a published release without downloading its installers: GitHub reports
// the SHA-256 of every file.
//
//   node scripts/verify-release.mjs v1.2.2
//   node scripts/verify-release.mjs v1.2.2 --provenance
//
// --provenance also downloads every package (over 1 GB) and verifies who built
// it. The Release workflow does that after publishing.
import { execFile } from "node:child_process";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { promisify } from "node:util";

const SOURCES = "yt-dlp-desktop-ffmpeg-source-materials.tar.zst";
const TARGETS = {
  "x86_64-pc-windows-msvc": ["x64-setup.exe"],
  "x86_64-apple-darwin": ["x64.dmg", "x86_64.app.tar.gz"],
  "aarch64-apple-darwin": ["aarch64.dmg", "aarch64.app.tar.gz"],
  "x86_64-unknown-linux-gnu": ["amd64.AppImage", "amd64.deb"],
};
const UPDATES = {
  "windows-x86_64": "x64-setup.exe",
  "windows-x86_64-nsis": "x64-setup.exe",
  "darwin-x86_64": "x86_64.app.tar.gz",
  "darwin-x86_64-app": "x86_64.app.tar.gz",
  "darwin-aarch64": "aarch64.app.tar.gz",
  "darwin-aarch64-app": "aarch64.app.tar.gz",
  "linux-x86_64": "amd64.AppImage",
  "linux-x86_64-appimage": "amd64.AppImage",
  "linux-x86_64-deb": "amd64.deb",
};

const packageName = (tag, suffix) => `yt-dlp.Desktop_${tag.slice(1)}_${suffix}`;
export const packages = (tag) =>
  Object.values(TARGETS).flat().map((suffix) => packageName(tag, suffix));

/** The small text files the checks read. */
export function textFiles(tag) {
  return [
    "latest.json",
    ...Object.keys(TARGETS).map((target) => `SHA256SUMS-${target}.txt`),
    ...new Set(Object.values(UPDATES).map((suffix) => `${packageName(tag, suffix)}.sig`)),
  ];
}

// GitHub ignores case in the owner and repository, but not in the rest of a link.
const normalizeLink = (url) =>
  url.replace(/^https:\/\/github\.com(\/[^/]+){2}/i, (start) => start.toLowerCase());

// Date turns February 30 into March 2, so the day must come back unchanged.
function isRfc3339(text) {
  if (typeof text !== "string") return false;
  const [, day] =
    /^(\d{4}-\d\d-\d\d)T([01]\d|2[0-3])(:[0-5]\d){2}(\.\d+)?(Z|[+-]([01]\d|2[0-3]):[0-5]\d)$/i.exec(text) ?? [];
  return Boolean(day && new Date(day).toJSON()?.startsWith(day));
}

/** Everything wrong with a release. `texts` maps each of `textFiles` to its content. */
export function findProblems(tag, release, latestTag, texts) {
  const problems = [];
  const expect = (ok, problem) => ok || problems.push(problem);
  expect(!release.draft, "The release is a draft.");
  expect(!release.prerelease, "The release is a prerelease.");
  expect(latestTag === tag, `The latest release is ${latestTag}, so apps won't be offered ${tag}.`);

  const digests = new Map(release.assets.map((asset) => [asset.name, asset.digest]));
  const links = new Map(release.assets.map((asset) => [asset.name, asset.browser_download_url]));
  const expected = [...packages(tag), ...textFiles(tag), SOURCES];
  for (const name of expected) expect(digests.has(name), `Missing: ${name}`);
  for (const name of digests.keys()) expect(expected.includes(name), `Unexpected file: ${name}`);

  for (const [target, suffixes] of Object.entries(TARGETS)) {
    const sums = new Map(
      (texts[`SHA256SUMS-${target}.txt`] ?? "")
        .split("\n")
        .map((line) => line.trim().match(/^([0-9a-f]{64})\s+\*?(.+)$/))
        .filter(Boolean)
        // GitHub replaces spaces in asset names with dots.
        .map(([, sum, name]) => [name.replaceAll(" ", "."), sum]),
    );
    for (const name of suffixes.map((suffix) => packageName(tag, suffix))) {
      const sum = sums.get(name);
      expect(sum && digests.get(name) === `sha256:${sum}`, `Checksum doesn't match: ${name}`);
    }
  }

  let manifest;
  try {
    manifest = JSON.parse(texts["latest.json"] ?? "");
  } catch {
    return [...problems, "latest.json is not valid JSON."];
  }
  if (!manifest || typeof manifest !== "object" || Array.isArray(manifest))
    return [...problems, "latest.json must contain an object."];
  expect(manifest.version === tag.slice(1), `latest.json offers version ${manifest.version}.`);
  // The updater rejects the whole manifest if either of these optional fields is invalid.
  const { notes, pub_date: date } = manifest;
  expect(notes == null || typeof notes === "string", "latest.json has notes that aren't text.");
  expect(date == null || isRfc3339(date), `latest.json has an invalid pub_date: ${date}`);
  const platforms = manifest.platforms ?? {};
  for (const name of Object.keys(platforms)) expect(Object.hasOwn(UPDATES, name), `Unexpected update platform: ${name}`);
  for (const [platform, suffix] of Object.entries(UPDATES)) {
    const name = packageName(tag, suffix);
    const { url, signature } = platforms[platform] ?? {};
    const expectedUrl = links.get(name);
    expect(
      typeof url === "string" && expectedUrl && normalizeLink(url) === normalizeLink(expectedUrl),
      `Wrong update link for ${platform}: ${url}`,
    );
    expect(
      signature && signature === texts[`${name}.sig`]?.trim(),
      `Wrong update signature for ${platform}.`,
    );
  }
  return problems;
}

const exec = promisify(execFile);
const gh = async (...args) => (await exec("gh", args, { maxBuffer: 32 * 1024 * 1024 })).stdout;

async function verifyProvenance(tag, release) {
  const problems = [];
  const repository = (await gh("repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner")).trim();
  for (const name of [...packages(tag), SOURCES]) {
    if (!release.assets.some((asset) => asset.name === name)) continue;
    const folder = await mkdtemp(join(tmpdir(), "verify-release-"));
    try {
      await gh("release", "download", tag, "--pattern", name, "--dir", folder);
      await gh(
        "attestation", "verify", join(folder, name), "--repo", repository,
        "--signer-workflow", `${repository}/.github/workflows/release.yml`,
        "--source-ref", `refs/tags/${tag}`,
      );
      console.log(`Provenance verified: ${name}`);
    } catch (error) {
      problems.push(`Provenance not verified: ${name}\n${error.stderr || error.message}`);
    } finally {
      await rm(folder, { recursive: true, force: true });
    }
  }
  return problems;
}

async function main(args) {
  const provenance = args.includes("--provenance");
  const [tag, ...rest] = args.filter((arg) => arg !== "--provenance");
  if (!/^v\d+\.\d+\.\d+$/.test(tag ?? "") || rest.length > 0) {
    console.error("Usage: node scripts/verify-release.mjs v<version> [--provenance]");
    return 2;
  }
  const [release, latest] = await Promise.all(
    [`tags/${tag}`, "latest"].map(async (path) => JSON.parse(await gh("api", `repos/{owner}/{repo}/releases/${path}`))),
  );
  const texts = Object.fromEntries(
    await Promise.all(
      release.assets
        .filter((asset) => textFiles(tag).includes(asset.name))
        .map(async (asset) => {
          const response = await fetch(asset.browser_download_url);
          if (!response.ok) throw new Error(`${asset.name}: HTTP ${response.status}`);
          return [asset.name, await response.text()];
        }),
    ),
  );
  const problems = findProblems(tag, release, latest.tag_name, texts);
  if (provenance) problems.push(...(await verifyProvenance(tag, release)));
  if (!/not yet code-signed/i.test(release.body ?? ""))
    console.log("Reminder: add the unsigned-installer warning to the release notes.");
  if (problems.length > 0) {
    console.error(problems.join("\n"));
    return 1;
  }
  console.log(`${tag} is good: ${release.assets.length} files, checksums and update links match.`);
  return 0;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  process.exitCode = await main(process.argv.slice(2));
}
