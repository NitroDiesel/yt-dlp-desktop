import { describe, expect, it } from "vitest";
import { findProblems, packages, textFiles } from "./verify-release.mjs";

const TAG = "v1.2.3";
const SUM = "a".repeat(64);
const file = (suffix) => `yt-dlp.Desktop_1.2.3_${suffix}`;

function published() {
  const texts = Object.fromEntries(textFiles(TAG).map((name) => [name, `signature of ${name.replace(/\.sig$/, "")}\n`]));
  const sums = packages(TAG).map((name) => `${SUM}  ${name.replace(".", " ")}`).join("\n");
  for (const name of Object.keys(texts)) if (name.startsWith("SHA256SUMS")) texts[name] = sums;
  const update = (suffix) => ({
    url: `https://github.com/o/r/releases/download/${TAG}/${file(suffix)}`,
    signature: `signature of ${file(suffix)}`,
  });
  const manifest = {
    version: "1.2.3",
    platforms: {
      "windows-x86_64": update("x64-setup.exe"),
      "windows-x86_64-nsis": update("x64-setup.exe"),
      "darwin-x86_64": update("x86_64.app.tar.gz"),
      "darwin-x86_64-app": update("x86_64.app.tar.gz"),
      "darwin-aarch64": update("aarch64.app.tar.gz"),
      "darwin-aarch64-app": update("aarch64.app.tar.gz"),
      "linux-x86_64": update("amd64.AppImage"),
      "linux-x86_64-appimage": update("amd64.AppImage"),
      "linux-x86_64-deb": update("amd64.deb"),
    },
  };
  const names = [...packages(TAG), ...textFiles(TAG), "yt-dlp-desktop-ffmpeg-source-materials.tar.zst"];
  const release = {
    draft: false,
    prerelease: false,
    assets: names.map((name) => ({ name, digest: `sha256:${SUM}` })),
  };
  return { release, texts, manifest };
}

function check(change = () => {}, latest = TAG) {
  const fixture = published();
  change(fixture);
  fixture.texts["latest.json"] = JSON.stringify(fixture.manifest);
  return findProblems(TAG, fixture.release, latest, fixture.texts);
}

describe("verify-release", () => {
  it("accepts a complete release", () => {
    expect(check()).toEqual([]);
  });

  it.each([
    ["draft", ({ release }) => (release.draft = true), "draft"],
    ["prerelease", ({ release }) => (release.prerelease = true), "prerelease"],
    ["missing file", ({ release }) => release.assets.shift(), `Missing: ${file("x64-setup.exe")}`],
    ["extra file", ({ release }) => release.assets.push({ name: "linuxdeploy.AppImage" }), "Unexpected file: linuxdeploy.AppImage"],
    ["changed file", ({ release }) => (release.assets[0].digest = `sha256:${"b".repeat(64)}`), "Checksum doesn't match"],
    ["old version", ({ manifest }) => (manifest.version = "1.2.2"), "offers version 1.2.2"],
    ["old link", ({ manifest }) => (manifest.platforms["linux-x86_64"].url = "https://x/v1.2.2/a"), "Wrong update link for linux-x86_64"],
    ["wrong signature", ({ manifest }) => (manifest.platforms["darwin-aarch64"].signature = "x"), "Wrong update signature for darwin-aarch64"],
    ["missing platform", ({ manifest }) => delete manifest.platforms["linux-x86_64-deb"], "Wrong update link for linux-x86_64-deb"],
  ])("reports a %s", (_, change, problem) => {
    expect(check(change).join("\n")).toContain(problem);
  });

  it("reports a release that isn't the latest", () => {
    expect(check(undefined, "v1.2.2")).toHaveLength(1);
  });
});
