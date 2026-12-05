// Modified by kdnk for wm on 2026-12-05. Original attribution is preserved in LICENSE.
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cgs::compositor::preview::{
    CaptureMode, CaptureResolution, PreviewCaptureSession, PreviewError, PreviewLayer,
    PreviewResult, PreviewSource, PreviewSurfaceFrame,
};
use cgs::compositor::with_disabled_actions;
use objc2::rc::Retained;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSEvent, NSNormalWindowLevel, NSPanel, NSView,
    NSWindowAnimationBehavior, NSWindowCollectionBehavior, NSWindowOrderingMode, NSWindowStyleMask,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGDisplayBounds, CGMainDisplayID};
use objc2_foundation::NSObjectProtocol;
use objc2_quartz_core::CALayer;
use tokio::sync::{Notify, watch};

use super::width_capture::WidthPreviews;
use crate::actor::app::WindowId;
use crate::actor::reactor::{Event, Sender};
use crate::actor::scrolling_preview::{Backing, Scene, Slice, WidthRequests};
use crate::actor::window_borders;
use crate::sys::geometry::{CGRectExt, IsWithin};
use crate::sys::screen::{CoordinateConverter, SpaceId};
use crate::sys::timer::Timer;
use crate::sys::window_server::{self, WindowServerId};

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = (WindowId, Sender)]
    struct SliceView;
    unsafe impl NSObjectProtocol for SliceView {}
    impl SliceView {
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _: Option<&NSEvent>) -> bool { true }

        #[unsafe(method(mouseDown:))]
        fn reveal(&self, _: &NSEvent) {
            let (wid, tx) = self.ivars();
            tx.send(Event::RevealWindow(*wid));
        }
    }
);

pub(super) struct Surface {
    pub(super) window: Retained<NSPanel>,
    pub(super) root: Retained<CALayer>,
}

impl Surface {
    pub(super) fn new(frame: CGRect, view: &NSView, level: isize, mtm: MainThreadMarker) -> Self {
        let window = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            frame,
            NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
            NSBackingStoreType::Buffered,
            false,
        );
        unsafe { window.setReleasedWhenClosed(false) };
        window.setAnimationBehavior(NSWindowAnimationBehavior::None);
        window.setOpaque(false);
        window.setHasShadow(false);
        window.setHidesOnDeactivate(false);
        window.setFloatingPanel(false);
        window.setLevel(level);
        window.setMovable(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setBecomesKeyOnlyIfNeeded(true);
        window.setExcludedFromWindowsMenu(true);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::Stationary | NSWindowCollectionBehavior::IgnoresCycle,
        );
        view.setWantsLayer(true);
        window.setContentView(Some(view));
        let root = view.layer().expect("layer-backed scrolling preview");
        root.setMasksToBounds(true);
        Self { window, root }
    }

    fn join_space(&self, space: SpaceId) -> bool {
        let id = WindowServerId::new(self.window.windowNumber() as u32);
        window_server::move_window_to_space(id, space).is_ok()
    }

    fn set_frame(&self, frame: CGRect) {
        if self.window.frame() != frame {
            self.window.setFrame_display(frame, false);
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        self.window.orderOut(None);
        self.window.close();
    }
}

fn present_pixels(
    pixels: &mut PreviewLayer,
    scale: f64,
    tile: Backing,
    bounds: CGRect,
    sample: &PreviewSurfaceFrame,
) {
    pixels.set_surface_frame(sample);
    let layer = pixels.layer();
    if layer.contentsScale() != scale {
        layer.setContentsScale(scale);
    }
    let [x, y, width, height] = sample.texture_coordinates().map(f64::from);
    let mut uv = CGRect::new(
        CGPoint::new(x, y),
        objc2_core_foundation::CGSize::new(width, height),
    );
    if tile.crop != tile.frame {
        uv.origin.x += (tile.crop.origin.x - tile.frame.origin.x) / tile.frame.size.width * width;
        uv.origin.y += (tile.crop.origin.y - tile.frame.origin.y) / tile.frame.size.height * height;
        uv.size.width *= tile.crop.size.width / tile.frame.size.width;
        uv.size.height *= tile.crop.size.height / tile.frame.size.height;
    }
    if layer.contentsRect() != uv {
        layer.setContentsRect(uv);
    }
    let frame = CGRect::new(
        CGPoint::new(
            tile.crop.origin.x - bounds.origin.x,
            bounds.max().y - tile.crop.max().y,
        ),
        tile.crop.size,
    );
    if layer.frame() != frame {
        layer.setFrame(frame);
    }
}

struct Panel {
    surface: Surface,
    pixels: PreviewLayer,
}

impl Panel {
    fn new(slice: &Slice, frame: CGRect, mtm: MainThreadMarker, tx: &Sender) -> Self {
        let view: Retained<SliceView> = unsafe {
            msg_send![super(SliceView::alloc(mtm).set_ivars((slice.wid, tx.clone()))), initWithFrame: CGRect::new(CGPoint::ZERO, frame.size)]
        };
        let level = window_server::window_level(slice.wsid.as_u32()).unwrap_or(NSNormalWindowLevel);
        let surface = Surface::new(frame, &view, level, mtm);
        let pixels = PreviewLayer::new();
        surface.root.addSublayer(pixels.layer());
        Self { surface, pixels }
    }
}

struct Underlay {
    surface: Surface,
    tiles: BTreeMap<(WindowId, WindowServerId), PreviewLayer>,
    handoff: Option<Instant>,
}

impl Underlay {
    fn new(space: SpaceId, frame: CGRect, mtm: MainThreadMarker) -> Option<Self> {
        let view =
            NSView::initWithFrame(NSView::alloc(mtm), CGRect::new(CGPoint::ZERO, frame.size));
        let surface = Surface::new(frame, &view, NSNormalWindowLevel - 1, mtm);
        surface.window.setIgnoresMouseEvents(true);
        if !surface.join_space(space) {
            return None;
        }
        Some(Self {
            surface,
            tiles: BTreeMap::new(),
            handoff: None,
        })
    }

    fn draw(&mut self, slice: &Slice, tile: Backing, sample: &PreviewSurfaceFrame) {
        let pixels = self.tiles.entry((slice.wid, slice.wsid)).or_insert_with(|| {
            let pixels = PreviewLayer::new();
            self.surface.root.addSublayer(pixels.layer());
            pixels
        });
        present_pixels(pixels, slice.scale, tile, slice.screen, sample);
    }
}

struct Source {
    since: Instant,
    sample: Option<PreviewSurfaceFrame>,
    previous_sample_at: Option<Instant>,
    width_backing_size: Option<CGSize>,
    backs_motion: bool,
    panel: Option<Panel>,
}

struct Previews {
    captures: PreviewCaptureSession,
    underlays: BTreeMap<SpaceId, Underlay>,
    recent_samples: VecDeque<(WindowId, WindowServerId, Instant)>,
    sources: BTreeMap<(SpaceId, WindowId, WindowServerId), Source>,
}

fn capture_request(slice: &Slice, width_backing_size: &mut Option<CGSize>) -> PreviewSource {
    let visible = slice.backing.filter(|tile| !slice.screen.intersection(&tile.crop).is_empty());
    let cropped =
        visible.filter(|tile| tile.crop != tile.frame && slice.in_motion && slice.clip.is_none());
    let size = if let Some(tile) = cropped {
        *width_backing_size.get_or_insert(tile.crop.size)
    } else {
        *width_backing_size = None;
        slice.frame.size
    };
    let (mode, priority) = if slice.clip.is_some() {
        (CaptureMode::Live, 2)
    } else if visible.is_none() {
        (CaptureMode::Snapshot, -1)
    } else if cropped.is_some() {
        (CaptureMode::Snapshot, 1)
    } else if slice.in_motion {
        (CaptureMode::Live, 1)
    } else {
        (CaptureMode::Snapshot, 0)
    };
    PreviewSource {
        window_id: slice.wsid.as_u32(),
        process_id: slice.wid.pid,
        mode,
        resolution: CaptureResolution::Exact {
            width: (size.width * slice.scale).round().max(1.) as usize,
            height: (size.height * slice.scale).round().max(1.) as usize,
        },
        priority,
        frame_interval: Duration::from_secs_f64(1. / 60.),
    }
}

impl Previews {
    fn set_scene(
        &mut self,
        scene: &Scene,
        widths: &WidthRequests,
        overlays: &mut WidthPreviews,
    ) -> PreviewResult<()> {
        self.sources.retain(|(space, wid, wsid), source| {
            let keep = scene
                .get(space)
                .is_some_and(|slices| slices.iter().any(|s| s.wid == *wid && s.wsid == *wsid));
            if !keep && let Some(sample) = &source.sample {
                // Keep identities for two eight-source capture sets. cgs owns the pixels.
                self.recent_samples.retain(|&(w, id, _)| (w, id) != (*wid, *wsid));
                if self.recent_samples.len() == 16 {
                    self.recent_samples.pop_front();
                }
                self.recent_samples.push_back((*wid, *wsid, sample.received_at()));
            }
            keep
        });
        let mut requests = Vec::new();
        for (&space, slices) in scene {
            for slice in slices {
                let source =
                    self.sources.entry((space, slice.wid, slice.wsid)).or_insert_with(|| {
                        let alpha =
                            window_server::WindowIterator::new(&[slice.wsid]).and_then(|iter| {
                                iter.advance()
                                    .filter(|w| w.pid() == slice.wid.pid)
                                    .map(|w| w.alpha())
                            });
                        let previous_sample_at = self
                            .recent_samples
                            .iter()
                            .rfind(|&&(wid, wsid, _)| {
                                wid == slice.wid && wsid == slice.wsid && alpha.is_some()
                            })
                            .map(|entry| entry.2);
                        Source {
                            since: Instant::now(),
                            sample: None,
                            previous_sample_at,
                            width_backing_size: None,
                            backs_motion: alpha.is_some_and(|alpha| alpha >= 1.),
                            panel: None,
                        }
                    });
                let was_resizing = source.width_backing_size.is_some();
                let request = capture_request(slice, &mut source.width_backing_size);
                if !was_resizing && source.width_backing_size.is_some() && source.backs_motion {
                    self.captures.refresh_snapshot(request.window_id, request.process_id);
                }
                requests.push(request);
            }
        }
        self.underlays.retain(|space, _| scene.contains_key(space));
        overlays.configure(widths, &mut requests, &mut self.captures);
        self.captures.set_sources(&requests)
    }

    fn render(&mut self, scene: &Scene, mtm: MainThreadMarker, tx: &Sender) -> PreviewResult<()> {
        self.captures.pump()?;
        let converter =
            CoordinateConverter::from_height(CGDisplayBounds(CGMainDisplayID()).size.height);
        with_disabled_actions(|| {
            for (&space, slices) in scene {
                let Some(first) = slices.first() else { continue };
                let Some(screen_frame) = converter.convert_rect(first.screen) else {
                    continue;
                };
                let moving = slices.iter().any(|s| s.in_motion);
                if !self.underlays.contains_key(&space)
                    && let Some(underlay) = Underlay::new(space, screen_frame, mtm)
                {
                    self.underlays.insert(space, underlay);
                }
                for slice in slices {
                    let source = self.sources.get_mut(&(space, slice.wid, slice.wsid)).unwrap();
                    if let Some(sample) =
                        self.captures.captured_frame(slice.wsid.as_u32()).filter(|sample| {
                            sample.process_id() == slice.wid.pid
                                && (sample.received_at() >= source.since
                                    || Some(sample.received_at()) == source.previous_sample_at)
                        })
                    {
                        if source.sample.is_none() {
                            tracing::debug!(
                                window_id = slice.wsid.as_u32(),
                                elapsed_ms = source.since.elapsed().as_millis() as u64,
                                in_motion = slice.in_motion,
                                reused = sample.received_at() < source.since,
                                "First scrolling preview sample received"
                            );
                        }
                        source.sample = Some(sample);
                    }
                    if let Some(underlay) = self.underlays.get_mut(&space) {
                        if let Some(tile) = slice.backing {
                            if source.backs_motion
                                && let Some(sample) = &source.sample
                            {
                                underlay.draw(slice, tile, sample);
                            }
                        } else {
                            underlay.tiles.remove(&(slice.wid, slice.wsid));
                        }
                    }
                    let Some(clip) = slice.clip else {
                        source.panel = None;
                        continue;
                    };
                    let (Some(frame), Some(sample)) =
                        (converter.convert_rect(clip), &source.sample)
                    else {
                        continue;
                    };
                    let is_new = source.panel.is_none();
                    let panel =
                        source.panel.get_or_insert_with(|| Panel::new(slice, frame, mtm, tx));
                    panel.surface.set_frame(frame);
                    present_pixels(
                        &mut panel.pixels,
                        slice.scale,
                        Backing::whole(slice.frame),
                        clip,
                        sample,
                    );
                    if !panel.pixels.has_frame() {
                        source.panel = None;
                        continue;
                    }
                    if is_new {
                        if !panel.surface.join_space(space) {
                            source.panel = None;
                            continue;
                        }
                        panel.surface.window.orderWindow_relativeTo(
                            NSWindowOrderingMode::Above,
                            slice.wsid.as_u32() as isize,
                        );
                    }
                }
                if let Some(underlay) = self.underlays.get_mut(&space) {
                    underlay.surface.set_frame(screen_frame);
                    underlay
                        .tiles
                        .retain(|&(wid, wsid), _| self.sources.contains_key(&(space, wid, wsid)));
                    let visible_pixels = slices.iter().any(|s| {
                        s.backing.is_some_and(|b| !s.screen.intersection(&b.crop).is_empty())
                            && underlay
                                .tiles
                                .get(&(s.wid, s.wsid))
                                .is_some_and(PreviewLayer::has_frame)
                    });
                    if moving && visible_pixels {
                        underlay.handoff = None;
                        if !underlay.surface.window.isVisible() {
                            underlay.surface.window.orderBack(None);
                        }
                    } else if underlay.surface.window.isVisible() {
                        let now = Instant::now();
                        let deadline = underlay
                            .handoff
                            .get_or_insert_with(|| now + Duration::from_millis(120));
                        if now >= *deadline || !visible_pixels {
                            underlay.surface.window.orderOut(None);
                            underlay.handoff = None;
                        } else if slices.iter().all(|slice| {
                            let source = &self.sources[&(space, slice.wid, slice.wsid)];
                            if !source.backs_motion
                                || slice.screen.intersection(&slice.frame).is_empty()
                            {
                                return true;
                            }
                            if slice.clip.is_some() {
                                return source.panel.is_some();
                            }
                            window_server::WindowIterator::new(&[slice.wsid]).is_some_and(|iter| {
                                iter.advance().is_some_and(|w| {
                                    w.pid() == slice.wid.pid
                                        && w.bounds().is_within(1., slice.frame)
                                })
                            })
                        }) {
                            let hz = underlay
                                .surface
                                .window
                                .screen()
                                .map_or(60, |s| s.maximumFramesPerSecond().clamp(1, 60));
                            *deadline =
                                (*deadline).min(now + Duration::from_secs_f64(2. / hz as f64));
                        }
                    } else {
                        underlay.handoff = None;
                    }
                }
            }
        });
        Ok(())
    }
}

pub(crate) async fn run(
    mut scenes: watch::Receiver<Scene>,
    tx: Sender,
    mut requests: watch::Receiver<WidthRequests>,
    width_wake: Arc<Notify>,
    borders: window_borders::WidthBorders,
) {
    let mut overlays = WidthPreviews::new(borders);
    let mtm = MainThreadMarker::new().expect("scrolling previews require the main thread");
    let wake = Arc::new(Notify::new());
    let mut previews = None;
    let mut retry_timer = Timer::manual();
    let mut waiting_to_retry = false;
    let mut last_error = None;
    let mut scene = scenes.borrow_and_update().clone();
    let mut scene_changed = true;
    loop {
        let widths = requests.borrow_and_update().clone();
        overlays.retain(&widths);
        let active_widths = widths.values().any(|r| !r.ticket.is_finished());
        if !active_widths && scene.values().all(Vec::is_empty) {
            previews = None;
            if waiting_to_retry {
                retry_timer.set_next_fire(Duration::MAX);
                waiting_to_retry = false;
            }
        } else if waiting_to_retry {
            for request in widths.values().filter(|r| !r.ticket.is_finished()) {
                request.ticket.finish();
            }
        } else {
            let active = match previews {
                Some(ref mut active) => Ok(active),
                None => {
                    scene_changed = true;
                    let pending = wake.clone();
                    PreviewCaptureSession::with_public_discovery(move || pending.notify_one()).map(
                        |captures| {
                            previews.insert(Previews {
                                captures,
                                sources: BTreeMap::new(),
                                underlays: BTreeMap::new(),
                                recent_samples: VecDeque::new(),
                            })
                        },
                    )
                }
            };
            match active.and_then(|active| {
                if scene_changed {
                    active.set_scene(&scene, &widths, &mut overlays)?;
                }
                active.render(&scene, mtm, &tx)?;
                overlays.present(&widths, &active.captures, mtm);
                Ok(())
            }) {
                Ok(()) => last_error = None,
                Err(error) => {
                    let kind = std::mem::discriminant(&error);
                    if last_error != Some(kind) {
                        match error {
                            PreviewError::PermissionDenied => tracing::warn!(
                                "Scrolling previews need Screen Recording access. Enable wm in System Settings > Privacy & Security > Screen & System Audio Recording."
                            ),
                            _ => tracing::warn!(?error, "Scrolling preview capture failed"),
                        }
                        last_error = Some(kind);
                    }
                    overlays.clear();
                    for request in widths.values().filter(|r| !r.ticket.is_finished()) {
                        request.ticket.finish();
                    }
                    previews = None;
                    retry_timer.set_next_fire(Duration::from_secs(5));
                    waiting_to_retry = true;
                }
            }
        }
        let handoff = previews
            .as_ref()
            .and_then(|p| p.underlays.values().filter_map(|u| u.handoff).min());
        scene_changed = tokio::select! {
            updated = requests.changed() => { if updated.is_err() { return; } true },
            _ = width_wake.notified() => true,
            _ = async { Timer::sleep(Duration::from_millis(16)).await }, if overlays.has_placed(&widths) => false,
            _ = async { Timer::sleep(handoff.unwrap().saturating_duration_since(Instant::now())).await }, if handoff.is_some() => false,
            changed = scenes.changed() => {
                if changed.is_err() { return; }
                scene = scenes.borrow_and_update().clone();
                true
            },
            _ = wake.notified() => false,
            _ = retry_timer.next(), if waiting_to_retry => {
                waiting_to_retry = false;
                true
            },
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_width_toggle_and_its_reversal_share_one_snapshot_until_live_clipping_or_settlement() {
        let wide = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
        let narrow = CGRect::new(CGPoint::new(500., 0.), CGSize::new(500., 800.));
        let mut slice = Slice {
            wid: WindowId::new(1, 1),
            wsid: WindowServerId::new(1),
            screen: wide,
            frame: narrow,
            backing: Some(Backing { frame: wide, crop: narrow }),
            clip: None,
            scale: 2.,
            in_motion: true,
        };
        let mut backing_size = None;
        let snapshot = capture_request(&slice, &mut backing_size);
        assert_eq!(snapshot.mode, CaptureMode::Snapshot);
        assert_eq!(snapshot.resolution, CaptureResolution::Exact {
            width: 1000,
            height: 1600
        });
        for width in [600., 850., 1000., 750.] {
            slice.frame = CGRect::new(CGPoint::new(1000. - width, 0.), CGSize::new(width, 800.));
            assert_eq!(capture_request(&slice, &mut backing_size), snapshot);
        }
        let partial = slice.frame;
        slice.backing = Some(Backing { frame: wide, crop: partial });
        assert_eq!(capture_request(&slice, &mut backing_size), snapshot);
        slice.clip = Some(narrow);
        let clipped = capture_request(&slice, &mut backing_size);
        assert_eq!(clipped.mode, CaptureMode::Live);
        assert_eq!(clipped.resolution, CaptureResolution::Exact {
            width: 1500,
            height: 1600
        });
        assert!(backing_size.is_none());
        slice.clip = None;
        slice.frame = wide;
        slice.in_motion = false;
        assert_eq!(
            capture_request(&slice, &mut backing_size).resolution,
            CaptureResolution::Exact { width: 2000, height: 1600 }
        );
    }

    #[test]
    fn visible_tiles_get_capture_capacity_before_offscreen_snapshots() {
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
        let mut tile = Slice {
            wid: WindowId::new(1, 1),
            wsid: WindowServerId::new(1),
            screen,
            frame: screen,
            backing: Some(Backing::whole(screen)),
            clip: None,
            scale: 1.,
            in_motion: false,
        };
        let mut backing_size = None;
        let idle = capture_request(&tile, &mut backing_size);
        tile.in_motion = true;
        let moving = capture_request(&tile, &mut backing_size);
        tile.frame.origin.x = 900.;
        tile.clip = Some(tile.screen.intersection(&tile.frame));
        let clipped = capture_request(&tile, &mut backing_size);
        tile.frame.origin.x = 1000.;
        tile.clip = None;
        assert_eq!(capture_request(&tile, &mut backing_size), moving);
        tile.backing = Some(Backing::whole(tile.frame));
        let outside = capture_request(&tile, &mut backing_size);
        assert_eq!(
            (clipped.mode, moving.mode),
            (CaptureMode::Live, CaptureMode::Live)
        );
        assert_eq!(
            (idle.mode, outside.mode),
            (CaptureMode::Snapshot, CaptureMode::Snapshot)
        );
        assert!(clipped.priority > moving.priority && moving.priority > idle.priority);
        assert!(idle.priority > outside.priority && outside.priority < 0);
    }
}
