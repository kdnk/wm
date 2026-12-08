// Modified by kdnk for wm on 2026-12-07. Original attribution is preserved in LICENSE.
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;

use cgs::compositor::preview::DesktopSnapshot;
use objc2::AnyThread;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSImage, NSScreen, NSWorkspace};
use objc2_core_graphics::CGImage;
use objc2_quartz_core::kCAGravityResizeAspectFill;

use super::*;
use crate::sys::screen::NSScreenExt;

const GEOMETRY_TOLERANCE: f64 = 1.;
const HANDOFF_LIMIT: Duration = Duration::from_millis(150);
const ROOM_CHECK_INTERVAL: Duration = Duration::from_millis(50);

fn uptime_ns() -> u64 {
    let mut time = nix::libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { nix::libc::clock_gettime(nix::libc::CLOCK_UPTIME_RAW, &mut time) };
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

fn image_contents(layer: &CALayer, image: &CGImage) {
    unsafe {
        layer.setContents(Some(&*(image as *const CGImage as *const AnyObject)));
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Hit {
    wid: WindowId,
    frame: CGRect,
}

fn hit_test(hits: &[Hit], point: CGPoint) -> Option<WindowId> {
    hits.iter().rev().find(|hit| hit.frame.contains(point)).map(|hit| hit.wid)
}

pub(super) struct StripViewState {
    hits: RefCell<Vec<Hit>>,
    clicked: Cell<bool>,
    tx: Sender,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = StripViewState]
    struct StripView;
    unsafe impl NSObjectProtocol for StripView {}
    impl StripView {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _: Option<&NSEvent>) -> bool { true }

        #[unsafe(method(mouseDown:))]
        fn reveal(&self, event: &NSEvent) {
            let state = self.ivars();
            state.clicked.set(true);
            let point = event.locationInWindow();
            if let Some(wid) = hit_test(&state.hits.borrow(), point) {
                tracing::debug!(?wid, time_ns = uptime_ns(), "Scrolling strip picked a window");
                state.tx.send(Event::RevealWindow(wid));
            }
        }
    }
);

struct WallpaperEntry {
    bounds: CGRect,
    scale: f64,
    snapshot: Option<DesktopSnapshot>,
    image: Option<Retained<CGImage>>,
    fallback: Option<Retained<CGImage>>,
}

#[derive(Default)]
struct WallpaperCache(BTreeMap<u32, WallpaperEntry>);

impl WallpaperCache {
    fn fallback_image(display_id: u32, mtm: MainThreadMarker) -> Option<Retained<CGImage>> {
        let screen = NSScreen::screens(mtm)
            .iter()
            .find(|screen| screen.get_number().ok().is_some_and(|id| id.as_u32() == display_id))?;
        let url = NSWorkspace::sharedWorkspace().desktopImageURLForScreen(&screen)?;
        let image = NSImage::initWithContentsOfURL(NSImage::alloc(), &url)?;
        unsafe { image.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None) }
    }

    fn ensure(&mut self, display_id: u32, scale: f64, mtm: MainThreadMarker, wake: &Arc<Notify>) {
        let bounds = CGDisplayBounds(display_id);
        let refresh = self
            .0
            .get(&display_id)
            .is_none_or(|entry| entry.bounds != bounds || entry.scale != scale);
        if refresh {
            let notify = wake.clone();
            let snapshot = DesktopSnapshot::new(display_id, scale, move || notify.notify_one())
                .map_err(|error| {
                    tracing::debug!(display_id, ?error, "Desktop snapshot unavailable")
                })
                .ok();
            let fallback = Self::fallback_image(display_id, mtm);
            self.0.insert(display_id, WallpaperEntry {
                bounds,
                scale,
                snapshot,
                image: None,
                fallback,
            });
        }
        if let Some(entry) = self.0.get_mut(&display_id)
            && let Some(pending) = &mut entry.snapshot
        {
            match pending.take_image() {
                Ok(Some(captured)) => {
                    entry.image = Some(captured);
                    entry.snapshot = None;
                }
                Err(error) => {
                    tracing::debug!(display_id, ?error, "Desktop wallpaper snapshot failed");
                    entry.snapshot = None;
                }
                Ok(None) => {}
            }
        }
    }

    fn image(&self, display_id: u32) -> Option<(CGRect, &CGImage)> {
        let entry = self.0.get(&display_id)?;
        let image = entry.image.as_deref().or(entry.fallback.as_deref())?;
        Some((entry.bounds, image))
    }
}

fn is_visible_slice(slice: &Slice) -> bool {
    let overlap = slice.screen.intersection(&slice.frame);
    !overlap.is_empty() && overlap.size.width > 1. && overlap.size.height > 1.
}

fn tile_layer_frame(frame: CGRect, screen: CGRect) -> CGRect {
    CGRect::new(
        CGPoint::new(frame.origin.x - screen.origin.x, screen.max().y - frame.max().y),
        frame.size,
    )
}

fn covers_screen_without_gaps(visible: &[&Slice], screen: CGRect) -> bool {
    if visible.is_empty() {
        return false;
    }
    let first = visible[0];
    if visible.iter().any(|slice| {
        (slice.frame.origin.y - first.frame.origin.y).abs() > GEOMETRY_TOLERANCE
            || (slice.frame.size.height - first.frame.size.height).abs() > GEOMETRY_TOLERANCE
    }) {
        return false;
    }
    let mut spans: Vec<(f64, f64)> =
        visible.iter().map(|s| (s.frame.min().x, s.frame.max().x)).collect();
    spans.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let mut covered = spans[0].0;
    if covered > screen.min().x + GEOMETRY_TOLERANCE {
        return false;
    }
    for (start, end) in spans {
        if start > covered + GEOMETRY_TOLERANCE {
            return false;
        }
        covered = covered.max(end);
    }
    covered >= screen.max().x - GEOMETRY_TOLERANCE
}

/// Evaluates whether a foreign WindowServer window would be improperly covered by a
/// scrolling strip at `NSNormalWindowLevel + 1`.
fn window_obstructs_strip(
    window: &window_server::WindowServerInfo,
    screen: CGRect,
    tiled_wsids: &[WindowServerId],
    own_panel_wsid: WindowServerId,
    own_pid: i32,
) -> bool {
    if window.id == own_panel_wsid || window.pid == own_pid {
        return false;
    }
    // Desktop/underlay sit below normal windows; floating/Dock/Menu Bar sit above our strip.
    if window.layer < 0 || window.layer > (NSNormalWindowLevel + 1) as i32 {
        return false;
    }
    if tiled_wsids.contains(&window.id) {
        return false;
    }
    let overlap = screen.intersection(&window.frame);
    // Ignore offscreen windows and one-point parked slivers from inactive workspaces/columns.
    !(overlap.is_empty() || overlap.size.width <= 2. || overlap.size.height <= 2.)
}

enum RoomCheck {
    Clear(Vec<window_server::WindowServerInfo>),
    QueryFailed,
    Obstructed(WindowServerId, i32, CGRect),
}

fn check_room_for_panel(
    space: SpaceId,
    screen: CGRect,
    tiled_wsids: &[WindowServerId],
    own_panel_wsid: WindowServerId,
) -> RoomCheck {
    let Some(ids) = window_server::try_space_window_list_for_connection(&[space.get()], 0, false)
    else {
        return RoomCheck::QueryFailed;
    };
    let ids: Vec<WindowServerId> = ids.into_iter().map(WindowServerId::new).collect();
    let windows = window_server::get_windows(&ids);
    let own_pid = std::process::id() as i32;
    if let Some(window) = windows
        .iter()
        .find(|window| window_obstructs_strip(window, screen, tiled_wsids, own_panel_wsid, own_pid))
    {
        return RoomCheck::Obstructed(window.id, window.layer, window.frame);
    }
    RoomCheck::Clear(windows)
}

fn native_tiles_settled(
    screen: CGRect,
    visible: &[&Slice],
    seen: &BTreeSet<(WindowId, WindowServerId)>,
    native: &[window_server::WindowServerInfo],
) -> bool {
    for slice in visible {
        if slice.clip.is_some() {
            continue;
        }
        let matched = native
            .iter()
            .find(|window| window.id == slice.wsid && window.pid == slice.wid.pid)
            .is_some_and(|window| {
                (window.frame.origin.x - slice.frame.origin.x).abs() <= GEOMETRY_TOLERANCE
            });
        if !matched {
            return false;
        }
    }
    for &(wid, wsid) in seen {
        if visible.iter().any(|slice| slice.wid == wid && slice.wsid == wsid) {
            continue;
        }
        let vacated = native
            .iter()
            .find(|window| window.id == wsid && window.pid == wid.pid)
            .is_none_or(|window| {
                let overlap = screen.intersection(&window.frame);
                overlap.is_empty() || overlap.size.width <= 2. || overlap.size.height <= 2.
            });
        if !vacated {
            return false;
        }
    }
    true
}

struct Handoff {
    deadline: Instant,
    next_check: Instant,
    matched_since: Option<Instant>,
}

struct StripSurface {
    surface: Surface,
    view: Retained<StripView>,
    backdrop: Retained<CALayer>,
    backdrop_image_ptr: Option<usize>,
    tiles_root: Retained<CALayer>,
    tiles: BTreeMap<(WindowId, WindowServerId), PreviewLayer>,
    seen_visible: BTreeSet<(WindowId, WindowServerId)>,
    active: bool,
    handoff: Option<Handoff>,
    refresh: Duration,
    last_room_check: Option<(Instant, bool)>,
    last_skip_reason: Option<&'static str>,
}

impl StripSurface {
    fn new(space: SpaceId, frame: CGRect, mtm: MainThreadMarker, tx: &Sender) -> Option<Self> {
        let view: Retained<StripView> = unsafe {
            msg_send![
                super(StripView::alloc(mtm).set_ivars(StripViewState {
                    hits: RefCell::new(Vec::new()),
                    clicked: Cell::new(false),
                    tx: tx.clone(),
                })),
                initWithFrame: CGRect::new(CGPoint::ZERO, frame.size)
            ]
        };
        let surface = Surface::new(frame, &view, NSNormalWindowLevel + 1, mtm);
        if !surface.join_space(space) {
            return None;
        }
        let backdrop = CALayer::layer();
        unsafe {
            backdrop.setContentsGravity(kCAGravityResizeAspectFill);
        }
        backdrop.setHidden(true);
        let tiles_root = CALayer::layer();
        tiles_root.setFrame(CGRect::new(CGPoint::ZERO, frame.size));
        surface.root.addSublayer(&backdrop);
        surface.root.addSublayer(&tiles_root);
        let hz = surface
            .window
            .screen()
            .map_or(60, |screen| screen.maximumFramesPerSecond().clamp(1, 120));
        Some(Self {
            surface,
            view,
            backdrop,
            backdrop_image_ptr: None,
            tiles_root,
            tiles: BTreeMap::new(),
            seen_visible: BTreeSet::new(),
            active: false,
            handoff: None,
            refresh: Duration::from_secs_f64(1. / hz as f64),
            last_room_check: None,
            last_skip_reason: None,
        })
    }

    fn panel_wsid(&self) -> WindowServerId {
        WindowServerId::new(self.surface.window.windowNumber() as u32)
    }

    fn update_refresh(&mut self) {
        if let Some(screen) = self.surface.window.screen() {
            let hz = screen.maximumFramesPerSecond().clamp(1, 120);
            self.refresh = Duration::from_secs_f64(1. / hz as f64);
        }
    }

    fn deactivate(&mut self, space: SpaceId, reason: &'static str) {
        if std::mem::replace(&mut self.active, false) {
            let panel = self.surface.window.windowNumber();
            self.surface.window.orderOut(None);
            if reason == "native bounds matched" {
                tracing::debug!(
                    ?space,
                    panel,
                    reason,
                    time_ns = uptime_ns(),
                    "Scrolling strip handed off"
                );
            } else {
                tracing::info!(
                    ?space,
                    panel,
                    reason,
                    time_ns = uptime_ns(),
                    "Scrolling strip handed off"
                );
            }
        }
        self.handoff = None;
        self.seen_visible.clear();
        self.last_room_check = None;
        self.view.ivars().clicked.set(false);
        self.view.ivars().hits.borrow_mut().clear();
        self.tiles.clear();
    }

    fn note_skip(&mut self, space: SpaceId, reason: &'static str) {
        if self.last_skip_reason != Some(reason) {
            self.last_skip_reason = Some(reason);
            tracing::info!(?space, reason, "Scrolling strip skipped");
        }
    }
}

pub(super) struct StripUpdate {
    pub(super) active: bool,
    pub(super) needs_flush: bool,
    pub(super) ack_epoch: u64,
    pub(super) prepare_clips: bool,
}

#[derive(Default)]
pub(super) struct Strips {
    surfaces: BTreeMap<SpaceId, StripSurface>,
    wallpapers: WallpaperCache,
}

impl Strips {
    pub(super) fn retain(&mut self, scene: &Scene) {
        self.surfaces.retain(|space, surface| {
            let keep = scene.contains_key(space);
            if !keep && surface.active {
                surface.deactivate(*space, "space removed");
            }
            keep
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn update(
        &mut self,
        space: SpaceId,
        slices: &[Slice],
        sources: &mut BTreeMap<(SpaceId, WindowId, WindowServerId), Source>,
        converter: &CoordinateConverter,
        mtm: MainThreadMarker,
        tx: &Sender,
        wake: &Arc<Notify>,
    ) -> StripUpdate {
        let Some(first) = slices.first() else {
            return StripUpdate {
                active: false,
                needs_flush: false,
                ack_epoch: 0,
                prepare_clips: false,
            };
        };
        let screen = first.screen;
        let display_id = first.display;
        let scale = first.scale;
        let moving = slices.iter().any(|slice| slice.in_motion);
        let eligible = slices.iter().all(|slice| slice.strip_eligible);
        let epoch = slices.iter().map(|slice| slice.strip_epoch).max().unwrap_or(0);

        self.wallpapers.ensure(display_id, scale, mtm, wake);
        let Some(screen_frame) = converter.convert_rect(screen) else {
            return StripUpdate {
                active: false,
                needs_flush: false,
                ack_epoch: epoch,
                prepare_clips: false,
            };
        };

        if !self.surfaces.contains_key(&space)
            && let Some(surface) = StripSurface::new(space, screen_frame, mtm, tx)
        {
            self.surfaces.insert(space, surface);
        }
        let Some(strip) = self.surfaces.get_mut(&space) else {
            return StripUpdate {
                active: false,
                needs_flush: false,
                ack_epoch: epoch,
                prepare_clips: false,
            };
        };

        let visible: Vec<&Slice> = slices.iter().filter(|s| is_visible_slice(s)).collect();
        if !eligible || visible.is_empty() {
            strip.deactivate(space, "scene became ineligible");
            if moving {
                strip.note_skip(space, "scene ineligible");
            } else {
                strip.last_skip_reason = None;
            }
            return StripUpdate {
                active: false,
                needs_flush: false,
                ack_epoch: epoch,
                prepare_clips: false,
            };
        }

        if !moving && !strip.active {
            strip.last_skip_reason = None;
            return StripUpdate {
                active: false,
                needs_flush: false,
                ack_epoch: epoch,
                prepare_clips: false,
            };
        }

        if strip.view.ivars().clicked.get() {
            strip.deactivate(space, "clicked");
            return StripUpdate {
                active: false,
                needs_flush: false,
                ack_epoch: epoch,
                prepare_clips: false,
            };
        }

        let wallpaper = self.wallpapers.image(display_id);
        let full_band = covers_screen_without_gaps(&visible, screen);
        if wallpaper.is_none() && !full_band {
            strip.deactivate(space, "wallpaper unavailable");
            strip.note_skip(space, "wallpaper unavailable");
            return StripUpdate {
                active: false,
                needs_flush: false,
                ack_epoch: epoch,
                prepare_clips: false,
            };
        }

        let now = Instant::now();
        let need_room_check = !strip.active
            || strip.last_room_check.is_none_or(|(checked, ok)| {
                !ok || now.saturating_duration_since(checked) >= ROOM_CHECK_INTERVAL
            });
        if need_room_check {
            let mut tiled_wsids: Vec<WindowServerId> = slices.iter().map(|s| s.wsid).collect();
            for &(_, wsid) in &strip.seen_visible {
                if !tiled_wsids.contains(&wsid) {
                    tiled_wsids.push(wsid);
                }
            }
            match check_room_for_panel(space, screen, &tiled_wsids, strip.panel_wsid()) {
                RoomCheck::Clear(native) => {
                    strip.last_room_check = Some((now, true));
                    for slice in slices {
                        if let Some(source) = sources.get_mut(&(space, slice.wid, slice.wsid))
                            && source.width_backing_size.is_none()
                            && let Some(actual) = native
                                .iter()
                                .find(|w| w.id == slice.wsid && w.pid == slice.wid.pid)
                                .map(|w| w.frame)
                        {
                            source.sync_native_frame(actual, slice.frame.size, now);
                        }
                    }
                }
                RoomCheck::QueryFailed => {
                    strip.last_room_check = Some((now, false));
                    strip.deactivate(space, "space window query failed");
                    strip.note_skip(space, "space window query failed");
                    return StripUpdate {
                        active: false,
                        needs_flush: false,
                        ack_epoch: epoch,
                        prepare_clips: false,
                    };
                }
                RoomCheck::Obstructed(blocker, layer, frame) => {
                    strip.last_room_check = Some((now, false));
                    tracing::info!(
                        ?space,
                        blocker = blocker.as_u32(),
                        layer,
                        ?frame,
                        "Scrolling strip obstructed by window"
                    );
                    strip.deactivate(space, "obstructed by window");
                    strip.note_skip(space, "obstructed by window");
                    return StripUpdate {
                        active: false,
                        needs_flush: false,
                        ack_epoch: epoch,
                        prepare_clips: false,
                    };
                }
            }
        }

        let missing = visible.iter().find(|slice| {
            !sources.get(&(space, slice.wid, slice.wsid)).is_some_and(|source| {
                source.has_fresh_sample_for(source.last_native_frame.map(|f| f.size))
            })
        });
        if let Some(slice) = missing {
            if strip.active {
                tracing::info!(
                    ?space,
                    wid = ?slice.wid,
                    wsid = slice.wsid.as_u32(),
                    "Scrolling strip missing sample for visible tile"
                );
            }
            strip.deactivate(space, "missing visible sample");
            strip.note_skip(space, "missing visible sample");
            return StripUpdate {
                active: false,
                needs_flush: false,
                ack_epoch: epoch,
                prepare_clips: false,
            };
        }

        strip.last_skip_reason = None;
        strip.surface.set_frame(screen_frame);
        let root_bounds = CGRect::new(CGPoint::ZERO, screen_frame.size);
        if strip.tiles_root.frame() != root_bounds {
            strip.tiles_root.setFrame(root_bounds);
        }

        if let Some((full_bounds, image)) = wallpaper {
            let backdrop_frame = tile_layer_frame(full_bounds, screen);
            if strip.backdrop.frame() != backdrop_frame {
                strip.backdrop.setFrame(backdrop_frame);
            }
            if strip.backdrop.contentsScale() != scale {
                strip.backdrop.setContentsScale(scale);
            }
            let ptr = image as *const CGImage as usize;
            if strip.backdrop_image_ptr != Some(ptr) {
                image_contents(&strip.backdrop, image);
                strip.backdrop_image_ptr = Some(ptr);
            }
            if strip.backdrop.isHidden() {
                strip.backdrop.setHidden(false);
            }
            if !strip.backdrop.isOpaque() {
                strip.backdrop.setOpaque(true);
            }
            if !strip.surface.root.isOpaque() {
                strip.surface.root.setOpaque(true);
            }
            if !strip.surface.window.isOpaque() {
                strip.surface.window.setBackgroundColor(Some(&NSColor::blackColor()));
                strip.surface.window.setOpaque(true);
            }
        } else {
            if !strip.backdrop.isHidden() {
                strip.backdrop.setHidden(true);
                strip.backdrop_image_ptr = None;
            }
            if strip.surface.root.isOpaque() {
                strip.surface.root.setOpaque(false);
            }
            if strip.surface.window.isOpaque() {
                strip.surface.window.setBackgroundColor(Some(&NSColor::clearColor()));
                strip.surface.window.setOpaque(false);
            }
        }

        strip.tiles.retain(|&(wid, wsid), _| {
            visible.iter().any(|slice| slice.wid == wid && slice.wsid == wsid)
        });
        let mut hits = Vec::with_capacity(visible.len());
        let mut all_presented = true;
        for slice in &visible {
            let source = &sources[&(space, slice.wid, slice.wsid)];
            let Some(sample) = &source.sample else {
                all_presented = false;
                break;
            };
            strip.seen_visible.insert((slice.wid, slice.wsid));
            let layer = strip.tiles.entry((slice.wid, slice.wsid)).or_insert_with(|| {
                let pixels = PreviewLayer::new();
                if source.corner_radius > 0. {
                    let ca = pixels.layer();
                    ca.setCornerCurve(unsafe { objc2_quartz_core::kCACornerCurveContinuous });
                    ca.setCornerRadius(source.corner_radius);
                    ca.setMasksToBounds(true);
                }
                strip.tiles_root.addSublayer(pixels.layer());
                pixels
            });
            let display_frame = tile_display_frame(
                slice.frame,
                source.last_native_frame,
                source.sample_native_size,
            );
            present_pixels(layer, slice.scale, Backing::whole(display_frame), screen, sample);
            if !layer.has_frame() {
                all_presented = false;
                break;
            }
            hits.push(Hit {
                wid: slice.wid,
                frame: tile_layer_frame(display_frame, screen),
            });
        }
        if !all_presented {
            strip.deactivate(space, "layer surface unavailable");
            strip.note_skip(space, "layer surface unavailable");
            return StripUpdate {
                active: false,
                needs_flush: false,
                ack_epoch: epoch,
                prepare_clips: false,
            };
        }
        *strip.view.ivars().hits.borrow_mut() = hits;

        if !strip.active {
            strip.active = true;
            strip.handoff = None;
            strip.view.ivars().clicked.set(false);
            strip.surface.window.orderFrontRegardless();
            strip.update_refresh();
            tracing::debug!(
                ?space,
                panel = strip.surface.window.windowNumber(),
                visible_tiles = visible.len(),
                time_ns = uptime_ns(),
                "Scrolling strip began"
            );
        }

        if moving {
            strip.handoff = None;
            return StripUpdate {
                active: true,
                needs_flush: true,
                ack_epoch: epoch,
                prepare_clips: false,
            };
        }

        let has_clips = visible.iter().any(|slice| slice.clip.is_some());
        let clips_ready = !has_clips
            || visible.iter().all(|slice| {
                slice.clip.is_none() || sources[&(space, slice.wid, slice.wsid)].panel.is_some()
            });
        let handoff = strip.handoff.get_or_insert(Handoff {
            deadline: now + HANDOFF_LIMIT,
            next_check: now,
            matched_since: None,
        });
        if now >= handoff.deadline {
            strip.deactivate(space, "native bounds timeout");
            return StripUpdate {
                active: false,
                needs_flush: false,
                ack_epoch: epoch,
                prepare_clips: has_clips,
            };
        }
        if now >= handoff.next_check {
            handoff.next_check = (now + strip.refresh).min(handoff.deadline);
            let mut wsids: Vec<WindowServerId> = visible
                .iter()
                .filter(|slice| slice.clip.is_none())
                .map(|slice| slice.wsid)
                .collect();
            for &(_, wsid) in &strip.seen_visible {
                if !wsids.contains(&wsid) {
                    wsids.push(wsid);
                }
            }
            let native = if wsids.is_empty() {
                Vec::new()
            } else {
                window_server::get_windows(&wsids)
            };
            if clips_ready && native_tiles_settled(screen, &visible, &strip.seen_visible, &native) {
                let matched_since = handoff.matched_since.get_or_insert(now);
                if now.saturating_duration_since(*matched_since) >= strip.refresh {
                    strip.deactivate(space, "native bounds matched");
                    return StripUpdate {
                        active: false,
                        needs_flush: false,
                        ack_epoch: epoch,
                        prepare_clips: has_clips,
                    };
                }
            } else {
                handoff.matched_since = None;
            }
        }
        StripUpdate {
            active: true,
            needs_flush: true,
            ack_epoch: epoch,
            prepare_clips: has_clips,
        }
    }

    pub(super) fn next_check(&self) -> Option<Instant> {
        self.surfaces
            .values()
            .filter(|strip| strip.active)
            .filter_map(|strip| strip.handoff.as_ref().map(|h| h.next_check))
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::window_server::WindowServerInfo;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> CGRect {
        CGRect::new(CGPoint::new(x, y), CGSize::new(width, height))
    }

    fn make_slice(pid: i32, id: u32, screen: CGRect, frame: CGRect) -> Slice {
        Slice {
            wid: WindowId::new(pid, id),
            wsid: WindowServerId::new(id),
            display: 1,
            screen,
            frame,
            backing: Some(Backing::whole(frame)),
            clip: None,
            scale: 2.,
            in_motion: true,
            strip_eligible: true,
            strip_epoch: 1,
        }
    }

    fn ws_info(id: u32, pid: i32, layer: i32, frame: CGRect) -> WindowServerInfo {
        WindowServerInfo {
            id: WindowServerId::new(id),
            pid,
            layer,
            frame,
            min_frame: CGSize::ZERO,
            max_frame: CGSize::ZERO,
        }
    }

    #[test]
    fn obstruction_check_ignores_higher_layers_desktop_tiled_and_parked_slivers() {
        let screen = rect(0., 31., 1920., 1049.);
        let tiled = [WindowServerId::new(10), WindowServerId::new(11)];
        let own = WindowServerId::new(99);
        let own_pid = 1;

        // Own process overlays (strip panel, drag preview, clip surfaces), desktop/underlay (< 0),
        // floating/Dock/Menu Bar (> NSNormalWindowLevel + 1), tiled windows, and 1-2px parked
        // slivers do not obstruct the strip.
        assert!(!window_obstructs_strip(
            &ws_info(99, own_pid, 1, screen),
            screen,
            &tiled,
            own,
            own_pid
        ));
        assert!(!window_obstructs_strip(
            &ws_info(98, own_pid, 0, rect(2., 49., 1018., 1277.)),
            screen,
            &tiled,
            own,
            own_pid
        ));
        assert!(!window_obstructs_strip(
            &ws_info(2, 2, -1, screen),
            screen,
            &tiled,
            own,
            own_pid
        ));
        assert!(!window_obstructs_strip(
            &ws_info(3, 2, 3, screen),
            screen,
            &tiled,
            own,
            own_pid
        ));
        assert!(!window_obstructs_strip(
            &ws_info(4, 2, 25, screen),
            screen,
            &tiled,
            own,
            own_pid
        ));
        assert!(!window_obstructs_strip(
            &ws_info(10, 2, 0, rect(0., 31., 960., 1049.)),
            screen,
            &tiled,
            own,
            own_pid
        ));
        assert!(!window_obstructs_strip(
            &ws_info(50, 3, 0, rect(1919., 31., 960., 1049.)),
            screen,
            &tiled,
            own,
            own_pid
        ));

        // A real unmanaged/floating normal-level window overlapping the screen does obstruct it.
        assert!(window_obstructs_strip(
            &ws_info(60, 4, 0, rect(400., 200., 600., 400.)),
            screen,
            &tiled,
            own,
            own_pid
        ));
    }

    #[test]
    fn handoff_waits_for_both_visible_targets_and_scrolled_offscreen_tiles_to_vacate() {
        let screen = rect(0., 31., 1920., 1049.);
        let tile_a = make_slice(1, 1, screen, rect(-960., 31., 960., 1049.));
        let tile_b = make_slice(2, 2, screen, rect(0., 31., 960., 1049.));
        let tile_c = make_slice(3, 3, screen, rect(960., 31., 960., 1049.));
        let visible = [&tile_b, &tile_c];
        let seen = BTreeSet::from([
            (tile_a.wid, tile_a.wsid),
            (tile_b.wid, tile_b.wsid),
            (tile_c.wid, tile_c.wsid),
        ]);

        // Visible tiles B and C have settled, but formerly visible tile A has not parked yet.
        let lagging_offscreen = [
            ws_info(1, 1, 0, rect(0., 31., 960., 1049.)),
            ws_info(2, 2, 0, rect(0., 31., 960., 1049.)),
            ws_info(3, 3, 0, rect(960., 31., 960., 1049.)),
        ];
        assert!(!native_tiles_settled(
            screen,
            &visible,
            &seen,
            &lagging_offscreen
        ));

        // Once A parks at the left edge (1px reveal), handoff is safe.
        let settled = [
            ws_info(1, 1, 0, rect(-959., 31., 960., 1049.)),
            ws_info(2, 2, 0, rect(0., 31., 960., 1049.)),
            ws_info(3, 3, 0, rect(960., 31., 960., 1049.)),
        ];
        assert!(native_tiles_settled(screen, &visible, &seen, &settled));
    }

    #[test]
    fn hit_test_resolves_multi_row_stacked_columns() {
        let screen = rect(0., 31., 1920., 1049.);
        let top = make_slice(1, 1, screen, rect(0., 31., 960., 500.));
        let bottom = make_slice(2, 2, screen, rect(0., 531., 960., 549.));
        let hits = [
            Hit {
                wid: top.wid,
                frame: tile_layer_frame(top.frame, screen),
            },
            Hit {
                wid: bottom.wid,
                frame: tile_layer_frame(bottom.frame, screen),
            },
        ];
        // Bottom-left view coordinates: bottom row has smaller y, top row has larger y.
        assert_eq!(hit_test(&hits, CGPoint::new(200., 100.)), Some(bottom.wid));
        assert_eq!(hit_test(&hits, CGPoint::new(200., 800.)), Some(top.wid));
    }

    #[test]
    fn screen_coverage_detects_gaps_and_stacked_columns() {
        let screen = rect(0., 31., 1920., 1049.);
        let left = make_slice(1, 1, screen, rect(0., 31., 960., 1049.));
        let right = make_slice(2, 2, screen, rect(960., 31., 960., 1049.));
        assert!(covers_screen_without_gaps(&[&left, &right], screen));

        let gapped = make_slice(2, 2, screen, rect(970., 31., 950., 1049.));
        assert!(!covers_screen_without_gaps(&[&left, &gapped], screen));
    }
}
