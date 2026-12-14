# Vendored cgs

This directory contains cgs 0.5.2 from [acsandmann/cgs](https://github.com/acsandmann/cgs/tree/bd7cdbc171904e7d6057cac074afbd72ce5c1bf9), revision `bd7cdbc171904e7d6057cac074afbd72ce5c1bf9`.

The source includes the exact capture changes from `tools/rift/cgs-exact-capture.patch` in [kdnk/dot](https://github.com/kdnk/dot). wm uses `CaptureResolution::Exact` and `Frame::native_pixel_size()` to wait for a resized window's native content. The three modified capture files and adjusted manifest carry dated fork notices. The library retains its cgs name and original license.

The capture session can also refresh one window's snapshot by WindowServer ID and process ID. wm uses the public ScreenCaptureKit window inventory for scrolling previews. During width changes, a snapshot behind the native windows covers temporary gaps between position and size updates.

Exact snapshots can omit content geometry while the capture buffer still contains transparent padding. The capture session checks the snapshot's alpha along a few rows and columns before presenting the painted bounds. `PreviewLayer` converts top-left capture UVs into bottom-left Core Animation `contentsRect` coordinates when the target layer's contents are unflipped, and `PreviewSurfaceFrame::surface_pixel_size()` exposes the surface dimensions so callers can align cropped resize backings without stretching.

The capture session budgets one output surface for a screenshot and eight for a live stream, including its bootstrap frame, queue, and presentation buffers. Scrolling can prepare several full-resolution tiles while live streams are running, and the open-session retained snapshot cache (`SESSION_FRAME_BYTES`) is sized to 512 MiB so wide Retina workspaces keep all offscreen tiles warm at full resolution during rapid multi-column jumps.

To prevent macOS from attaching a per-window purple sharing indicator (`WINDOW_SHARING_INDICATOR`) to captured windows, live streams never use `SCContentFilter::initWithDesktopIndependentWindow`. Stationary on-screen live sources (`CaptureMode::Live`) stream through `SCContentFilter::initWithDisplay_excludingWindows` cropped to the window's display-local bounds, updating `sourceRect` when bounds change and updating the exclusion filter on fresh discovery. Moving, clipped, or partially offscreen live sources (`CaptureMode::LiveMoving` or windows outside display bounds) capture live frames through an interval-paced `SCScreenshotManager` loop.

Only the crate manifest, build script, library sources, and license files are included. Manifest entries for omitted upstream native tests and examples are removed. The crate remains excluded from the Rift workspace and is used through a relative path dependency.

The upstream GPL-3.0 license is in `LICENSE`. The third-party notice is in `third-party/ProgressiveBlurHeader.LICENSE`.
