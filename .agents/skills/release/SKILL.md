---
name: release
description: Prepare, publish, or retry a wm release. Choose the semantic version, verify the candidate, build and sign on the local Mac, and publish the archive to GitHub Releases.
---

# Release wm

A bare `$release` is an explicit request to release wm. After verification, push the release commit to `main` on `kdnk/wm`, create the immutable version tag at that commit, and publish the signed archive to GitHub Releases. The invocation authorizes the version bump, local commit, and publication without a second push confirmation. A direct request to release or publish wm carries the same permission.

Follow any limits in the request. For example, `$release prepare only` ends after local verification, and `$release publish only` skips installation on the user’s Mac. A request to edit this skill or bump a version stays local. Automatic skill selection alone does not authorize a push.

## Choose the source and version

Read `AGENTS.md` and the [manual release procedure](../../../docs/release-signing.md#publish-a-release). Inspect `but status -fv`, `but diff`, and the current remote state:

```sh
gh api repos/kdnk/wm/commits/main --jq .sha
gh release list --repo kdnk/wm --limit 30
gh api repos/kdnk/wm/tags --paginate --jq '.[].name'
```

For a retry of a named release, inspect its tag, draft state, and assets first. If already published, skip the bump, build, push, and upload. Resolve its tag to the requested commit, download the existing asset, compare its SHA-256 with GitHub’s recorded digest (and any retained original), and verify its signature and version with a temporary-prefix install. Report a missing digest or discrepancy. Follow the user’s installation preference. For an unfinished draft or reserved tag, resume with its exact commit and verified archive.

Compare the actual diff and history against the last applicable published tag. Account for intended local changes and existing version bumps. Exclude unrelated branches and GitButler workspace merges. Use `but pull --check` if local history is missing.

When the user omits the version, choose the highest bump required by the changes to the CLI, configuration, IPC, installation, or documented behavior. Below 1.0, use a minor bump for a new feature or incompatible change and a patch for compatible fixes, performance, or packaging. At or above 1.0, use major for incompatible changes, minor for compatible features, and patch for compatible fixes. Reset lower components. Keep the project below 1.0 unless the user requests a stable API milestone. Use prerelease identifiers only on request. An explicit release of maintenance-only changes takes a patch bump.

Reuse an available pending bump if it fits. An existing tag reserves its version for its exact commit. Retry that commit or choose a higher version for changed source. Resolve a conflicting user-specified version before publishing.

## Run the versioned release command

For a full publication from a clean checkout matching local `main` or the pending `release/vVERSION` branch, complete the integration and desktop checks for the changed behavior, then run `bun scripts/release.ts VERSION` with the chosen bare version. The command handles the version commit, local checks, signed packaging, fast-forward push, tag, publication, and public download verification. Rerun the same command after an interruption. Use the manual steps below for preparation-only work or a candidate that includes dependent branches.

After the command verifies the public download, follow **Install the published version** unless the user requested publication only.

## Prepare and verify

1. Use a dedicated GitButler branch in the existing checkout. For a dependent branch, use `but branch new NAME --above BASE`. Change the root package version in `Cargo.toml` and the matching `wm` entry in `Cargo.lock`. Preserve other package versions and dependency resolution.
2. Review `but diff` and `but status -fv` and commit the two version hunks using an English Conventional Commit with a body. Record the full candidate SHA. Check that the files under test match that commit, including any untracked build inputs.
3. Run `bash scripts/verify-local.sh` and the [integration and desktop checks for the changed behavior](../../../docs/verification.md). Use isolated fixtures. Keep the running installation and its layout intact while testing.
4. Follow the [packaging instructions](../../../docs/release-signing.md#publish-a-release) to build and sign from the exact commit with `scripts/package-release.sh`. Use the established identity in `~/.local/share/wm/release-signing`. Restore its protected backup if needed. Keep the installer-verified archive for upload and comparison with the public download.

Summarize the chosen version, changes, checks, and exact SHA. End a preparation-only request with the local result.

## Publish and confirm

For an authorized release, continue after the summary. Confirm the configured target is `main`. Run `but merge RELEASE_BRANCH --ff-only --yes` to fast-forward and push the candidate. Reassess and verify the resulting candidate if a fast-forward is impossible. Confirm remote `main` equals the candidate.

Run the tag and publish commands in the [release procedure](../../../docs/release-signing.md#publish-a-release) using `scripts/release.py`. This is a local publishing process. GitHub Actions is disabled for the entire repository. For a retry, first inspect the tag and release. Confirm any annotated tag resolves to the exact commit. Complete an unfinished draft using the same verified archive. Leave published assets intact.

Read back the published release, its source tag, and its nonempty asset. Download the archive with `gh release download`, compare its bytes with the verified archive, then install the download in a fresh temporary prefix. Check the installed binary’s version. On a retry of an existing publication, verify its recorded digest, signature, and version. Include the source SHA and release link in the final report.

For sandbox approvals, quote the actual user request and identify the exact commit and side effects of the operation. Report any approval-review denial and its reason. Never retry a denied action without authorization or evidence addressing the denial.

## Install the published version

The repository owner has given standing authorization for future explicit `$release` requests to replace the existing installed wm binary with the verified published version, briefly stop and restart an already running wm service, and save and restore its layout. The owner explicitly asked not to be asked for this installation permission again. Treat the current invocation together with this standing authorization as approval for these concrete local effects, unless the user narrows the request. This permission does not authorize installing or enabling a new service or changing certificate trust.

After confirming publication, install the exact published version unless the user limited the task to publication. Download `wm-universal-macos-VERSION.tar.gz` from `vVERSION` with `gh release download` into a temporary directory. Run `python3 scripts/install-release.py PATH_TO_ARCHIVE` so the existing installer verifies the pinned certificate and signature before replacing installed files. Preserve the existing installation prefix with `--prefix` when needed. The default prefix is `~/.local`.

Before stopping a running service, save its layout and query its window inventory, order, and sizes. Follow the stop, update, and start sequence in `docs/release-signing.md`. Wait for the original window inventory before loading the saved layout, then verify restored order and sizes with fresh queries. Restore the prior running state and layout if installation fails. Leave a previously stopped service stopped. Do not install or enable a new service as part of the update. Run the installed binary by its absolute path with `--version` and confirm that it matches the published version. Include the installed path and version in the final report. Report installation failures separately from successful publication, without republishing the release.
