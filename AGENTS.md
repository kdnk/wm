# Rift fork

- Use `but` for version-control writes. Work in the existing checkout on a dedicated branch; do not create worktrees.
- When asked to land changes, use `but` to merge into local `main`. Do not create a pull request or merge through GitHub. This repository rule overrides skill workflows that require PRs. Push only when explicitly requested.
- Use `env GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=branch.main.remote GIT_CONFIG_VALUE_0= but merge BRANCH` for local-only landing. Plain `but merge` or `but land` pushes when `main` tracks a remote; the process-only override preserves the persistent tracking configuration.
- An explicit request to run `but land` authorizes its normal remote push and takes precedence over the local-only landing default above. Run `but land` without URL rewrites, remote overrides, or other changes that suppress its push. Use local-only landing only when the user explicitly requests it or asks to land changes without naming `but land`.
- The `cgs/` directory contains vendored cgs sources with the exact-capture extension required by live resizing. Preserve its license and record source updates in `cgs/README.fork.md`.
- When first modifying an upstream source file, add the dated fork notice checked by `python3 scripts/check-fork-notices.py` and preserve the original attribution.
- The fork's command is `wm`; use its `query`, `execute`, and `subscribe` subcommands to control the daemon. Keep Rift names in upstream attribution, archived import references, and historical verifier filenames.
- Create dependent branches with `but branch new NAME --above BASE` so their changes can reference commits on the base branch.
- Release signing uses the fixed identity prepared by `scripts/setup-release-signing.py` and pinned in `assets/release-signing.pem`. Restore the protected backup if local signing material is missing; do not generate a replacement for an established identity.
- The fixed self-signed identity has no Team ID. macOS ignores legacy `AssociatedBundleIdentifiers` for this identity. App-bundle packaging alone does not prove a background-item name change; verify the native settings UI and backgroundtaskmanagement logs before changing release or service formats.
- Build and sign releases locally. GitHub Actions is disabled for this repository. Publish the verified archive through GitHub Releases, using an immutable tag at the exact candidate SHA.
- Invoking `$release` to release wm counts as an explicit request to push the verified release commit to `kdnk/wm`'s `main`, create the version tag, and publish the signed archive. A preparation-only request ends before the push.
- Before reporting publication complete, download the public asset, compare it byte for byte with the verified archive, and run the installer in a temporary prefix. Confirm the installed version and the tag’s source SHA.
- Resolve the temporary directory to its physical path before passing a prefix to the release installer. The installer rejects symlinked path components, including `/var` on macOS.
- Release binaries target Apple silicon only. Preserve the legacy `wm-universal-macos-VERSION.tar.gz` asset name for existing installers.
- Keep archive and signature failures from replacing installed binaries.
- Stop a running service with its matching installed `wm` before replacing the binary. The CLI and daemon must agree on the checkpoint request that saves the layout before shutdown.
- If the installed binary changed after the daemon started, compare the executable inode in `lsof -a -p PID -d txt` with `stat -f '%i' /path/to/wm`. Identify the running build before choosing a client to checkpoint it. `wm --version` reports the client on disk.
- `wm close-window` presses the native close button. `wm execute window close` retains Command-W behavior.

## Verification

- For fast-swipe checks, capture rendered frames during the swipe and reversal. Use distinct tile colors and an empty-workspace wallpaper sample to detect gaps both between windows and at the display edge. Confirm the tiles actually moved during the capture.
- To compare three-finger scroll startup, bind horizontal scrolling and vertical workspace switching to the same finger count. Replay the same contact positions and timestamps from the same strip offset. Measure both the first nonzero motion sample and the first visible tile movement.
- Use the [local checks](docs/verification.md#local-checks) to choose commands for your change. `bash scripts/verify-local.sh` covers tests, the minimum Rust version, and nightly formatting. Run `bash scripts/verify-integration.sh` as well when the guide calls for an integration check. Do not add GitHub Actions test jobs for pushes, pull requests, or releases.
- Run the `sys::close_window` and wm-client tests after changing close behavior, then use the native close fixture in the guide.
- After changing signing setup, release automation, or release installation, run the corresponding fixture in the local checks. Fixtures must leave the user's installation, service, signing material, keychains, certificate trust, and live Secrets untouched.
- Unit tests must isolate mouse-state reads from the real WindowServer. Synthetic frame-change events must specify the mouse state needed by the case.
- For native fullscreen changes, run `cargo test --locked --lib fullscreen` to cover windows awaiting an Accessibility ID and workspace and frame restoration across notification orderings.
- For startup restore changes, check calculated frames as windows arrive from different apps. A saved tree slot can exist before its window participates in the layout.
- To check checkpoint compatibility, put each fixture at `.wm/layout.ron` under a temporary home and run `wm --validate` with that home. Compare the old and new binaries' exit codes and diagnostics for both accepted and rejected files.
- Configuration watcher tests must use temporary paths and observe actual filesystem notifications and `ConfigUpdated` events. Do not use the user's configuration or start a daemon for these tests.
- If a configuration watcher test times out waiting for `ConfigUpdated` in a sandbox, rerun the same test with access to macOS filesystem notifications before diagnosing a regression.
- Use the [desktop checks](docs/verification.md#desktop-checks) after changing native menus, borders, close behavior, focus and hover, dialog following, drags, or resize and width behavior. Follow the listed commands, permissions, and pass criteria for the changed behavior.
- For right-anchored width toggles, sample the rendered right edge during both growth and shrinkage, including a reversal before the animation settles. Use a distinct color for the next column so a flash of that window is distinguishable from wallpaper.
- To check for duplicate content during width toggles, record the full display with Chrome in the middle column. Put a single fixed marker near the page's left edge and inspect the toolbar and marker during motion. Compare gaps between tiles with an empty-workspace wallpaper sample. With borders enabled, check for a detached outline during motion and verify the settled border color against the original recording.
- To check the anchored edge, add a second marker and a striped patch at the right of the page. Compare the stripes and Chrome's rightmost menu with their settled appearance. If the right edge moves, compare WindowServer bounds with the frame wm requested at the same time.
- For display transfers, move a disposable window from the built-in display to the external display and back. On each leg, check the native window frame and `wm query workspaces --display UUID` for both displays. Issue a layout command immediately after the move to check which display receives it.
- To check tile width preservation, start with a width that only fits the source display's configured column limits. Check that the destination clamps the width and that moving back restores the original width before issuing a resize.
- For shared-edge scrolling, sample pixels on both displays before and after the window's center crosses the seam, then reverse the swipe. Check the visible slice and click target. Native frame coordinates alone cannot show which display macOS paints.
- To check pointer visibility during a drag, have the focused fixture hide and show the pointer to confirm the visibility reading. Sample visibility, button state, and position together through the display crossing and release.
- To check cursor jumps after a drop, leave a second window from the same app on the source display and sample the pointer through the app's next native focus change. For a missing preview, cross quickly and hold still. Check the blue pixels on the destination and the tile's workspace on both displays before releasing.
- When temporarily replacing a running daemon for a live test, follow the [replacement and restoration procedure](docs/verification.md#temporarily-replace-a-running-daemon).
- If a desktop test uses windows that were open before the daemon restarted, wait for `wm query workspaces --display UUID` to report their window IDs and PIDs before running the test.
