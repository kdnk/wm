# Sign and publish wm releases

Maintainers build and sign wm on an Apple silicon Mac. GitHub hosts the source, version tag, and signed release archive. GitHub Actions is disabled for this repository.

## Signing identity

Use the established identity in `~/.local/share/wm/release-signing`. The encrypted key pair is in `identity.p12` and its password is in `password`. Store the directory with mode `0700` and the files with mode `0600`. The public certificate must match `assets/release-signing.pem`.

To validate the local identity, run `python3 scripts/setup-release-signing.py --local-only`. If the identity is missing, restore the directory from its protected backup. Changing the certificate changes the identity macOS uses for the existing installation’s permissions.

## Publish a release

From a clean checkout matching local `main` or the pending `release/vVERSION` branch, run the Bun command with the bare version you intend to publish. Complete the [integration and desktop checks for the changed behavior](verification.md) first.

```sh
bun scripts/release.ts 0.19.3
```

The command sets the wm version in both Cargo files, runs the local checks, and builds the signed archive. It fast-forwards and pushes `main`, creates the tag, publishes the archive, and verifies the public download in a temporary installation.

Run the same command again to resume an interrupted publication or verify an existing release. Before pushing `main`, the command records which commit it verified for the version. A retry uses that commit and archive even if `main` has advanced. Until publication succeeds, keep both the `vVERSION` symlink and the archive directory named after the commit SHA under `~/Library/Caches/wm/releases` or `$XDG_CACHE_HOME/wm/releases`.

### Manual procedure

Start with a release commit that sets the root package version in both Cargo files. Set `release_sha` to its full Git SHA, `version` to the bare version, and `release_dir` to a fresh directory outside the checkout. The local packager needs stable Rust with the Apple silicon target, Apple’s Command Line Tools, OpenSSL 3 or later, and a trusted `rcodesign` on PATH.

1. Verify the exact candidate with `bash scripts/verify-local.sh` and the [checks for the changed behavior](verification.md). Run these from a checkout matching the candidate.
2. Build the archive with `bash scripts/package-release.sh "$release_sha" "$release_dir"`. The helper builds from the committed source, signs the ARM64 binary as `git.kdnk.wm`, and tests the archive with the installer in a temporary prefix. It uses the established certificate without changing Keychain trust. The archive retains the filename `wm-universal-macos-VERSION.tar.gz` for existing installers.
3. Once authorized to publish, fast-forward local and remote `main` to the verified release commit using GitButler. Confirm the SHA with `gh api repos/kdnk/wm/commits/main --jq .sha`. Create or verify the immutable version tag and publish the archive with the commands below.

```sh
python3 scripts/release.py tag --repo kdnk/wm --sha "$release_sha" --tag "v$version"
python3 scripts/release.py publish --repo kdnk/wm --sha "$release_sha" --tag "v$version" --asset "$release_dir/wm-universal-macos-$version.tar.gz"
```

4. Read back the published release and tag. Download the asset to a fresh directory, compare it to the local archive, and run the installer against the download before announcing publication.

```sh
gh release view "v$version" --repo kdnk/wm --json tagName,isDraft,url,assets
gh api "repos/kdnk/wm/git/ref/tags/v$version" --jq .object
gh release download "v$version" --repo kdnk/wm --pattern "wm-universal-macos-$version.tar.gz" --dir "$release_dir/download"
cmp "$release_dir/wm-universal-macos-$version.tar.gz" "$release_dir/download/wm-universal-macos-$version.tar.gz"
python3 scripts/install-release.py "$release_dir/download/wm-universal-macos-$version.tar.gz" --prefix "$release_dir/public-check"
"$release_dir/public-check/bin/wm" --version
```

The release must be public, the tag must resolve to the candidate, and the installed binary must print `wm VERSION`. If publication stops at a draft, retry using the same verified archive and commit. For an already published release, verify the existing asset. Use a new version for a changed source or replacement binary.

## Install a signed release

On macOS with Python 3.8 or later and curl, run:

```sh
curl -fsSL https://raw.githubusercontent.com/kdnk/wm/main/install.sh | sh
```

The bootstrap downloads the standalone Python installer to a temporary directory and forwards its arguments. No repository checkout or GitHub CLI is required. To install a specific version, pass its release archive URL.

```sh
curl -fsSL https://raw.githubusercontent.com/kdnk/wm/main/install.sh | sh -s -- \
  --url 'https://github.com/kdnk/wm/releases/download/v0.23.1/wm-universal-macos-0.23.1.tar.gz'
```

The URL must point to a versioned archive in `kdnk/wm` and include the same version in the tag and archive name. You can also pass `--version v0.23.1` after the pipe. From a checkout, `python3 scripts/install-release.py` accepts a local release archive for offline installation.

The installer downloads public releases over HTTPS and checks the bundled certificate against its embedded SHA-256 pin before verifying the `git.kdnk.wm` identifier and signature. A test checks that the pin matches `assets/release-signing.pem`. The installer verifies every architecture before replacing installed files.

The default prefix is `~/.local`. `wm` goes in `bin`, and the default configuration, public certificate, and licenses go in `share/wm/release`. The installer preserves user configuration and `share/wm/release-signing`.

Updates leave any existing `bin/wm-cli` untouched. Use `wm query`, `wm execute`, and `wm subscribe` for IPC commands. The current installer accepts single-binary archives. Older two-binary archives require an older installer compatible with that archive.

Failed replacements roll back to the previous files. If rollback also fails, the installer reports the retained backup directory. It does not change certificate trust, sign binaries, or operate the service.

When updating a running service, save the layout and record the original window inventory before stopping it with the matching installed binary. Install the public download and start the updated binary. Wait for the original windows to return before loading the saved layout, then verify workspace assignments, order, and sizes. Preserve a stopped service’s state. See the [desktop replacement procedure](verification.md#temporarily-replace-a-running-daemon) for the backup and restore commands.

## Test changes

```sh
python3 tests/release-signing-setup-test.py
python3 tests/release-workflow-test.py
python3 tests/release-command-test.py
python3 tests/install-release-test.py
```

The signing fixtures use real OpenSSL operations and a fake GitHub CLI. The release fixtures exercise planning, immutable tag creation, draft recovery, and publication with fake GitHub responses. Installer fixtures use isolated prefixes and fake download and signature commands, plus a real macOS rejection check for an unrelated binary. They do not create real tags or releases, register secrets, change keychains or trust settings, or operate the wm service.
