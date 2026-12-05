#!/usr/bin/env bun
import { $, semver } from "bun";
import { existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, readlinkSync, realpathSync, renameSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";

const usage = "Usage: bun scripts/release.ts VERSION\nVerify, sign, push main, publish to kdnk/wm, and check the public download.";
const repo = "kdnk/wm";
const remoteArgs = ["--repo", repo];
const cacheRoot = join(process.env.XDG_CACHE_HOME || join(homedir(), "Library/Caches"), "wm/releases");

type Release =
  | { state: "published"; sha: string; digest: string; url: string }
  | { state: "draft" | "unpublished"; sha: string | null };

async function inspect(tag: string): Promise<Release> {
  return await $`python3 scripts/release.py inspect ${remoteArgs} --tag ${tag}`.json();
}

async function assertCheckout(sha: string) {
  const changed = await $`git diff --quiet ${sha} --`.quiet().nothrow();
  if (changed.exitCode !== 0 || (await $`git ls-files --others --exclude-standard -z`.text()).length) {
    throw new Error("Release source differs from the checkout. Land the intended changes and start from a clean main or release branch.");
  }
}

async function checkTarget() {
  const target = await $`but config target --json`.json();
  const remote = (await $`git config --get branch.main.remote`.text()).trim();
  const merge = (await $`git config --get branch.main.merge`.text()).trim();
  const pushUrls = (await $`git remote get-url --push --all ${remote}`.text()).trim();
  const wmRemote = /^(?:https:\/\/github\.com\/|git@github\.com:|ssh:\/\/git@github\.com\/)kdnk\/wm(?:\.git)?$/;
  if (target.branch !== `${remote}/main` || merge !== "refs/heads/main" ||
      !wmRemote.test(target.remote_url) || !wmRemote.test(pushUrls)) {
    throw new Error("GitButler must target main on kdnk/wm before releasing.");
  }
}

async function commitVersion(version: string, branch: string) {
  const files = ["Cargo.toml", "Cargo.lock"];
  const originals = files.map(path => readFileSync(path, "utf8"));
  const manifestVersion = /(^\[package\]\r?\n(?:(?!^\[)[\s\S])*?^version\s*=\s*")([^"]+)"/m;
  const lockedVersion = /(^\[\[package\]\]\r?\nname = "wm"\r?\nversion = ")([^"]+)"/m;
  const current = manifestVersion.exec(originals[0])?.[2];
  if (!current || lockedVersion.exec(originals[1])?.[2] !== current) {
    throw new Error("Cargo.toml and Cargo.lock must agree on the wm package version.");
  }
  if (current === version) return false;
  if (semver.order(version, current) <= 0) {
    throw new Error(`Choose a version higher than ${current}.`);
  }
  const updated = [manifestVersion, lockedVersion].map((pattern, i) =>
    originals[i].replace(pattern, (_, prefix: string) => `${prefix}${version}"`)
  );
  try {
    files.forEach((path, i) => writeFileSync(path, updated[i]));
    await $`but diff`;
    await $`but status -fv`;
    const message = `chore(release): bump wm to ${version}\n\nSet the package and lockfile versions for the signed wm ${version} release.`;
    await $`but commit -b ${branch} -m ${message} ${files}`;
  } catch (error) {
    for (const [i, path] of files.entries()) {
      if (readFileSync(path, "utf8") === updated[i]) writeFileSync(path, originals[i]);
    }
    throw error;
  }
  return true;
}

async function digest(path: string) {
  return "sha256:" + new Bun.CryptoHasher("sha256").update(await Bun.file(path).arrayBuffer()).digest("hex");
}

async function packageCandidate(sha: string, name: string, reserved: boolean) {
  const directory = join(cacheRoot, sha);
  const archive = join(directory, name);
  if (existsSync(directory)) {
    if (await digest(archive) !== readFileSync(join(directory, "digest"), "utf8")) {
      throw new Error(`Cached archive failed its checksum: ${archive}`);
    }
    return archive;
  }
  if (reserved) throw new Error(`Restore the verified archive for ${sha} at ${archive}, or resume with the retained archive using the manual release procedure.`);
  await $`bash scripts/verify-local.sh`;
  await assertCheckout(sha);
  mkdirSync(cacheRoot, { recursive: true, mode: 0o700 });
  const staging = mkdtempSync(join(cacheRoot, ".package-"));
  try {
    await $`bash scripts/package-release.sh ${sha} ${staging}`;
    writeFileSync(join(staging, "digest"), await digest(join(staging, name)));
    renameSync(staging, directory);
  } finally {
    rmSync(staging, { recursive: true, force: true });
  }
  return archive;
}

async function remoteMain() {
  return (await $`gh api repos/kdnk/wm/commits/main --jq .sha`.text()).trim();
}

function readPinnedCandidate(pin: string) {
  if (!lstatSync(pin, { throwIfNoEntry: false })) return null;
  const candidate = readlinkSync(pin);
  if (!/^[0-9a-f]{40}$/.test(candidate)) throw new Error(`Invalid release candidate at ${pin}.`);
  return candidate;
}

function pinCandidate(pin: string, candidate: string) {
  try {
    symlinkSync(candidate, pin);
  } catch (error) {
    if (!(error instanceof Error && "code" in error && error.code === "EEXIST")) throw error;
    if (readPinnedCandidate(pin) !== candidate) throw new Error(`Another commit is already pinned at ${pin}.`);
  }
}

async function prepare(version: string, name: string) {
  await checkTarget();
  const branch = `release/v${version}`;
  const ref = `refs/heads/${branch}`;
  const branchExists = await $`git show-ref --verify --quiet ${ref}`.quiet().nothrow();
  if (branchExists.exitCode > 1) throw new Error(`Cannot inspect ${branch}.`);
  const base = branchExists.exitCode === 0 ? ref : "refs/heads/main";
  const before = (await $`git rev-parse --verify ${base}`.text()).trim();
  const main = await remoteMain();
  await $`git merge-base --is-ancestor ${main} ${before}`;
  await $`git merge-base --is-ancestor refs/heads/main ${before}`;
  await assertCheckout("HEAD");
  await assertCheckout(before);
  const bumped = await commitVersion(version, branch);
  if (!bumped && branchExists.exitCode === 1 && main !== before) {
    await $`but branch new ${branch}`;
    if ((await $`git rev-parse --verify ${ref}`.text()).trim() !== before) {
      throw new Error(`Place ${branch} at the local version commit ${before} before releasing.`);
    }
  }
  const candidate = bumped ? (await $`git rev-parse --verify ${ref}`.text()).trim() : before;
  await $`git merge-base --is-ancestor ${before} ${candidate}`;
  await assertCheckout(candidate);
  console.log(`Preparing wm ${version} at ${candidate}`);
  const archive = await packageCandidate(candidate, name, false);
  await assertCheckout(candidate);
  return { candidate, archive };
}

async function assertRemoteMainContains(tag: string, candidate: string) {
  const comparison = `repos/${repo}/compare/${candidate}...main`;
  const status = (await $`gh api ${comparison} --jq .status`.text()).trim();
  if (status !== "ahead" && status !== "identical") throw new Error(`${tag} is outside the history of remote main.`);
}

async function ensureCandidateOnMain(tag: string, candidate: string) {
  const main = await remoteMain();
  if (main === candidate) return;
  const fastForward = await $`git merge-base --is-ancestor ${main} ${candidate}`.quiet().nothrow();
  if (fastForward.exitCode === 0) {
    const branch = `release/${tag}`;
    const ref = `refs/heads/${branch}`;
    await $`git merge-base --is-ancestor refs/heads/main ${candidate}`;
    await assertCheckout(candidate);
    await checkTarget();
    if ((await $`git rev-parse --verify ${ref}`.text()).trim() !== candidate) throw new Error("Release branch moved during verification.");
    await $`but merge ${branch} --ff-only --yes`;
    if (await remoteMain() === candidate) return;
  }
  await assertRemoteMainContains(tag, candidate);
}

async function release(version: string) {
  const tag = `v${version}`;
  const name = `wm-universal-macos-${version}.tar.gz`;
  const pin = join(cacheRoot, tag);
  let published = await inspect(tag);
  const pinned = readPinnedCandidate(pin);
  if (pinned && published.sha && pinned !== published.sha) {
    throw new Error(`${tag} points to ${published.sha}, but the verified candidate is ${pinned}.`);
  }
  let verifiedArchive: string | undefined;
  if (published.state !== "published") {
    const reserved = published.sha ?? pinned;
    const { candidate, archive } = reserved
      ? { candidate: reserved, archive: await packageCandidate(reserved, name, true) }
      : await prepare(version, name);
    if (!reserved) pinCandidate(pin, candidate);
    if (published.sha) {
      await assertRemoteMainContains(tag, candidate);
    } else {
      await ensureCandidateOnMain(tag, candidate);
    }
    verifiedArchive = archive;
    await $`python3 scripts/release.py tag ${remoteArgs} --sha ${candidate} --tag ${tag}`;
    await $`python3 scripts/release.py publish ${remoteArgs} --sha ${candidate} --tag ${tag} --asset ${archive}`;
    published = await inspect(tag);
    if (published.state !== "published" || published.sha !== candidate) throw new Error("GitHub did not confirm the release at the verified commit.");
  }
  const temporary = mkdtempSync(join(realpathSync(tmpdir()), "wm-public-"));
  try {
    await $`gh release download ${tag} ${remoteArgs} --pattern ${name} --dir ${temporary}`;
    const download = join(temporary, name);
    if (await digest(download) !== published.digest) throw new Error("Public download differs from GitHub's asset digest.");
    const original = join(cacheRoot, published.sha, name);
    if (verifiedArchive || existsSync(original)) await $`cmp ${verifiedArchive ?? original} ${download}`;
    const prefix = join(temporary, "install");
    await $`python3 scripts/install-release.py ${download} --prefix ${prefix}`;
    const installed = (await $`${join(prefix, "bin/wm")} --version`.text()).trim();
    if (installed !== `wm ${version}`) throw new Error(`Public archive reported ${installed}.`);
    console.log(`Verified ${installed} at ${published.sha}\n${published.url}`);
  } finally {
    rmSync(temporary, { recursive: true, force: true });
  }
}

const args = Bun.argv.slice(2);
const number = "(?:0|[1-9][0-9]*)";
const pre = `(?:${number}|[0-9]*[A-Za-z-][0-9A-Za-z-]*)`;
const versionPattern = new RegExp(`^${number}\\.${number}\\.${number}(?:-${pre}(?:\\.${pre})*)?(?:\\+[0-9A-Za-z-]+(?:\\.[0-9A-Za-z-]+)*)?$`);
if (args.length === 1 && ["--help", "-h"].includes(args[0])) {
  console.log(usage);
} else if (args.length !== 1 || !versionPattern.test(args[0]) || args[0] !== args[0].trim()) {
  console.error(usage);
  process.exitCode = 2;
} else {
  process.chdir(join(import.meta.dir, ".."));
  try {
    await release(args[0]);
  } catch (error) {
    const diagnostic = error instanceof $.ShellError && error.stderr.toString().trim();
    console.error(diagnostic || (error instanceof Error ? error.message : error));
    process.exitCode = 1;
  }
}
