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
use objc2_quartz_core::{CALayer, CATransaction};
use tokio::sync::{Notify, watch};

use crate::actor::app::WindowId;
use crate::actor::reactor::{Event, Sender};
use crate::actor::scrolling_preview::{Backing, Scene, Slice, SpacePreview, StripGate};
use crate::sys::geometry::{CGRectExt, IsWithin};
use crate::sys::screen::{CoordinateConverter, SpaceId};
use crate::sys::timer::Timer;
use crate::sys::window_server::{self, WindowServerId};

mod strip;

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

struct Surface {
    window: Retained<NSPanel>,
    root: Retained<CALayer>,
}

impl Surface {
    fn new(frame: CGRect, view: &NSView, level: isize, mtm: MainThreadMarker) -> Self {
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
        let root = CALayer::layer();
        root.setFrame(CGRect::new(CGPoint::ZERO, frame.size));
        root.setMasksToBounds(true);
        view.setLayer(Some(&root));
        view.setWantsLayer(true);
        window.setContentView(Some(view));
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
        let local = CGRect::new(CGPoint::ZERO, frame.size);
        if self.root.frame() != local {
            self.root.setFrame(local);
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        self.window.orderOut(None);
        self.window.close();
    }
}

fn backing_for_sample(
    tile: Backing,
    surface_pixels: (usize, usize),
    texture_uv: [f32; 4],
) -> Backing {
    if tile.crop == tile.frame
        || (tile.crop.size.height - tile.frame.size.height).abs() > 1.
        || tile.crop.size.height <= 0.
    {
        return tile;
    }
    let painted_w = surface_pixels.0 as f64 * f64::from(texture_uv[2]);
    let painted_h = surface_pixels.1 as f64 * f64::from(texture_uv[3]);
    if painted_w <= 0. || painted_h <= 0. {
        return tile;
    }
    let captured_width = tile.crop.size.height * (painted_w / painted_h);
    if captured_width <= tile.crop.size.width + 1. {
        return Backing::whole(tile.crop);
    }
    if (captured_width - tile.frame.size.width).abs() <= 1. {
        return tile;
    }
    let width = captured_width;
    let frame = if (tile.crop.max().x - tile.frame.max().x).abs() <= 1. {
        CGRect::new(
            CGPoint::new(tile.crop.max().x - width, tile.frame.origin.y),
            CGSize::new(width, tile.frame.size.height),
        )
    } else if (tile.crop.min().x - tile.frame.min().x).abs() <= 1. {
        CGRect::new(
            CGPoint::new(tile.crop.min().x, tile.frame.origin.y),
            CGSize::new(width, tile.frame.size.height),
        )
    } else {
        return tile;
    };
    Backing { frame, crop: tile.crop }
}

fn contents_rect(texture_uv: [f32; 4], tile: Backing, contents_flipped: bool) -> CGRect {
    let [x, y, width, height] = texture_uv.map(f64::from);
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
    if !contents_flipped {
        uv.origin.y = 1.0 - (uv.origin.y + uv.size.height);
    }
    uv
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
    let texture_uv = sample.texture_coordinates();
    let tile = backing_for_sample(tile, sample.surface_pixel_size(), texture_uv);
    let uv = contents_rect(texture_uv, tile, layer.contentsAreFlipped());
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

    fn draw(
        &mut self,
        slice: &Slice,
        tile: Backing,
        sample: &PreviewSurfaceFrame,
        corner_radius: f64,
    ) {
        let pixels = self.tiles.entry((slice.wid, slice.wsid)).or_insert_with(|| {
            let pixels = PreviewLayer::new();
            if corner_radius > 0. {
                let layer = pixels.layer();
                layer.setCornerCurve(unsafe { objc2_quartz_core::kCACornerCurveContinuous });
                layer.setCornerRadius(corner_radius);
                layer.setMasksToBounds(true);
            }
            self.surface.root.addSublayer(pixels.layer());
            pixels
        });
        present_pixels(pixels, slice.scale, tile, slice.screen, sample);
    }
}

const SIZE_TOLERANCE: f64 = 2.;
const MAX_VISIBLE_SNAPSHOT_AGE: Duration = Duration::from_millis(250);
const SIZE_POLL_INTERVAL: Duration = Duration::from_millis(40);
const SIZE_REFRESH_SETTLE: Duration = Duration::from_millis(35);
const SIZE_POLL_LIMIT: u8 = 15;
const SIZE_REFRESH_LIMIT: u8 = 3;

pub(super) fn tile_display_frame(
    slice_frame: CGRect,
    native_frame: Option<CGRect>,
    sample_size: Option<CGSize>,
) -> CGRect {
    if let (Some(native), Some(captured)) = (native_frame, sample_size)
        && captured.is_within(SIZE_TOLERANCE, native.size)
        && !native.size.is_within(SIZE_TOLERANCE, slice_frame.size)
    {
        return CGRect::new(CGPoint::new(slice_frame.origin.x, native.origin.y), native.size);
    }
    slice_frame
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleArrival {
    Accept,
    Discard { refresh_now: bool },
}

struct Source {
    since: Instant,
    sample: Option<PreviewSurfaceFrame>,
    sample_native_size: Option<CGSize>,
    last_native_frame: Option<CGRect>,
    needs_refresh_on_arrival: bool,
    refresh_snapshot_at: Option<Instant>,
    refresh_in_flight: bool,
    refresh_attempts_remaining: u8,
    resize_poll_at: Option<Instant>,
    resize_poll_remaining: u8,
    previous_sample_at: Option<Instant>,
    width_backing_size: Option<CGSize>,
    backs_motion: bool,
    corner_radius: f64,
    panel: Option<Panel>,
}

impl Source {
    fn sync_native_frame(&mut self, actual: CGRect, target_size: CGSize, now: Instant) {
        let size_changed = self
            .last_native_frame
            .is_some_and(|prev| !prev.size.is_within(SIZE_TOLERANCE, actual.size));
        self.last_native_frame = Some(actual);
        let sample_mismatched = self
            .sample_native_size
            .is_some_and(|captured| !captured.is_within(SIZE_TOLERANCE, actual.size));
        if size_changed {
            self.refresh_in_flight = false;
            self.refresh_attempts_remaining = SIZE_REFRESH_LIMIT;
            self.schedule_refresh(now);
        } else if sample_mismatched
            && self.refresh_snapshot_at.is_none()
            && !self.refresh_in_flight
            && self.refresh_attempts_remaining > 0
        {
            self.schedule_refresh(now);
        }
        if !actual.size.is_within(SIZE_TOLERANCE, target_size) {
            if self.resize_poll_at.is_none() && self.resize_poll_remaining > 0 {
                self.resize_poll_at = Some(now + SIZE_POLL_INTERVAL);
            }
        } else {
            self.resize_poll_at = None;
            self.resize_poll_remaining = SIZE_POLL_LIMIT;
        }
    }

    fn schedule_refresh(&mut self, now: Instant) {
        self.previous_sample_at = None;
        if self.sample.is_some() {
            // Retain the previous sample so an immediate width toggle still
            // has an opaque underlay while the foreground strip waits for
            // the post-resize refresh to arrive.
            self.since = now;
            if self.sample_native_size.is_none() {
                self.needs_refresh_on_arrival = true;
            }
            self.refresh_snapshot_at = Some(now + SIZE_REFRESH_SETTLE);
        } else {
            // Keep waiting for any in-flight snapshot at the old size so we can
            // discard it and trigger a fresh capture once it settles in cgs.
            self.needs_refresh_on_arrival = true;
            self.refresh_snapshot_at = Some(now + SIZE_REFRESH_SETTLE);
        }
    }

    fn take_due_refresh(&mut self, now: Instant) -> bool {
        if !self.refresh_snapshot_at.is_some_and(|at| now >= at) {
            return false;
        }
        self.refresh_snapshot_at = None;
        self.since = now;
        self.previous_sample_at = None;
        if !self.backs_motion {
            return false;
        }
        self.refresh_in_flight = true;
        self.refresh_attempts_remaining = self.refresh_attempts_remaining.saturating_sub(1);
        true
    }

    fn on_sample_arrival(&mut self, live_native: Option<CGSize>, now: Instant) -> SampleArrival {
        let expected_native = self.last_native_frame.map(|f| f.size);
        if self.needs_refresh_on_arrival
            && live_native.is_none_or(|actual| {
                expected_native.is_some_and(|expected| !actual.is_within(SIZE_TOLERANCE, expected))
            })
        {
            self.needs_refresh_on_arrival = false;
            self.refresh_in_flight = false;
            self.since = now;
            self.previous_sample_at = None;
            self.sample = None;
            self.sample_native_size = None;
            let refresh_now = self.refresh_snapshot_at.is_none()
                && self.refresh_attempts_remaining > 0
                && self.backs_motion;
            if refresh_now {
                self.refresh_in_flight = true;
                self.refresh_attempts_remaining -= 1;
            }
            return SampleArrival::Discard { refresh_now };
        }
        self.needs_refresh_on_arrival = false;
        self.refresh_in_flight = false;
        let verified_match = match (live_native, expected_native) {
            (Some(actual), Some(expected)) => actual.is_within(SIZE_TOLERANCE, expected),
            (None, Some(_)) => self.refresh_snapshot_at.is_none(),
            _ => true,
        };
        if verified_match {
            self.refresh_snapshot_at = None;
            self.refresh_attempts_remaining = SIZE_REFRESH_LIMIT;
        } else if self.refresh_snapshot_at.is_none() && self.refresh_attempts_remaining > 0 {
            self.refresh_snapshot_at = Some(now + SIZE_REFRESH_SETTLE);
        }
        self.sample_native_size = live_native.or(expected_native);
        SampleArrival::Accept
    }

    fn has_fresh_sample_for(&self, native_size: Option<CGSize>) -> bool {
        if !self.backs_motion
            || self.sample.is_none()
            || self.refresh_snapshot_at.is_some()
            || self.refresh_in_flight
            || self.needs_refresh_on_arrival
        {
            return false;
        }
        match (self.sample_native_size, native_size) {
            (Some(captured), Some(actual)) => captured.is_within(SIZE_TOLERANCE, actual),
            _ => true,
        }
    }

    fn has_current_pixels_for_visible_window(&self, screen: CGRect, now: Instant) -> bool {
        self.last_native_frame.is_none_or(|frame| !substantially_visible(frame, screen))
            || self.sample.as_ref().is_some_and(|sample| {
                now.saturating_duration_since(sample.received_at()) <= MAX_VISIBLE_SNAPSHOT_AGE
            })
    }
}

struct Previews {
    strips: strip::Strips,
    captures: PreviewCaptureSession,
    underlays: BTreeMap<SpaceId, Underlay>,
    recent_samples: VecDeque<(WindowId, WindowServerId, Instant, Option<CGSize>)>,
    sources: BTreeMap<(SpaceId, WindowId, WindowServerId), Source>,
}

fn substantially_visible(frame: CGRect, screen: CGRect) -> bool {
    let visible = screen.intersection(&frame);
    !visible.is_empty() && visible.size.width * 2.0 >= frame.size.width
}

fn capture_request(slice: &Slice, width_backing_size: &mut Option<CGSize>) -> PreviewSource {
    let visible = slice.backing.filter(|tile| !slice.screen.intersection(&tile.crop).is_empty());
    let cropped =
        visible.filter(|tile| tile.crop != tile.frame && slice.in_motion && slice.clip.is_none());
    let size = if let Some(tile) = cropped {
        *width_backing_size.get_or_insert_with(|| {
            if (slice.frame.size.width - tile.frame.size.width).abs()
                < (slice.frame.size.width - tile.crop.size.width).abs()
            {
                tile.frame.size
            } else {
                tile.crop.size
            }
        })
    } else {
        *width_backing_size = None;
        slice.frame.size
    };
    let (mode, priority, fps) = if slice.clip.is_some() {
        (CaptureMode::LiveMoving, 2, 60.)
    } else if visible.is_none() {
        let distance = (slice.screen.min().x - slice.frame.max().x)
            .max(slice.frame.min().x - slice.screen.max().x)
            .max(0.);
        let priority = if distance <= slice.screen.size.width * 0.5 {
            -1
        } else if distance <= slice.screen.size.width {
            -2
        } else {
            -3
        };
        (CaptureMode::Snapshot, priority, 60.)
    } else if cropped.is_some() {
        (CaptureMode::Snapshot, 1, 60.)
    } else if slice.in_motion {
        (CaptureMode::LiveMoving, 1, 60.)
    } else if slice.strip_eligible
        && visible.is_some_and(|tile| substantially_visible(tile.crop, slice.screen))
    {
        (CaptureMode::Live, 0, 15.)
    } else {
        (CaptureMode::Snapshot, 0, 60.)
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
        frame_interval: Duration::from_secs_f64(1. / fps),
    }
}

impl Previews {
    fn set_scene(&mut self, scene: &Scene) -> PreviewResult<()> {
        let now = Instant::now();
        self.sources.retain(|(space, wid, wsid), source| {
            let keep = scene
                .get(space)
                .is_some_and(|p| p.slices.iter().any(|s| s.wid == *wid && s.wsid == *wsid));
            if !keep && let Some(sample) = &source.sample {
                // Keep identities for up to 32 retained capture sources. cgs owns the pixels.
                self.recent_samples.retain(|&(w, id, _, _)| (w, id) != (*wid, *wsid));
                if self.recent_samples.len() == 32 {
                    self.recent_samples.pop_front();
                }
                self.recent_samples.push_back((
                    *wid,
                    *wsid,
                    sample.received_at(),
                    source.sample_native_size,
                ));
            }
            keep
        });
        let existing_wsids: Vec<WindowServerId> = scene
            .iter()
            .flat_map(|(&space, preview)| {
                let sources = &self.sources;
                preview
                    .slices
                    .iter()
                    .filter(move |s| sources.contains_key(&(space, s.wid, s.wsid)))
                    .map(|s| s.wsid)
            })
            .collect();
        let existing_native = if existing_wsids.is_empty() {
            Vec::new()
        } else {
            window_server::get_windows(&existing_wsids)
        };
        let mut requests = Vec::new();
        for (&space, preview) in scene {
            for slice in &preview.slices {
                let existed = self.sources.contains_key(&(space, slice.wid, slice.wsid));
                let source =
                    self.sources.entry((space, slice.wid, slice.wsid)).or_insert_with(|| {
                        let window =
                            window_server::WindowIterator::new(&[slice.wsid]).and_then(|iter| {
                                iter.advance()
                                    .filter(|w| w.pid() == slice.wid.pid)
                                    .map(|w| (w.alpha(), w.corner_radius(), w.bounds()))
                            });
                        let native_frame = window.map(|(_, _, bounds)| bounds);
                        let previous_sample_at = self
                            .recent_samples
                            .iter()
                            .rfind(|&&(wid, wsid, _, captured_size)| {
                                wid == slice.wid
                                    && wsid == slice.wsid
                                    && native_frame.is_some_and(|actual| {
                                        captured_size.is_none_or(|s| {
                                            s.is_within(SIZE_TOLERANCE, actual.size)
                                        })
                                    })
                            })
                            .map(|entry| entry.2);
                        let (alpha, corner_radius) =
                            window.map(|(a, r, _)| (a, r)).unwrap_or_default();
                        let resize_poll_at = native_frame
                            .filter(|actual| {
                                !actual.size.is_within(SIZE_TOLERANCE, slice.frame.size)
                            })
                            .map(|_| now + SIZE_POLL_INTERVAL);
                        Source {
                            since: now,
                            sample: None,
                            sample_native_size: None,
                            last_native_frame: native_frame,
                            needs_refresh_on_arrival: false,
                            refresh_snapshot_at: None,
                            refresh_in_flight: false,
                            refresh_attempts_remaining: SIZE_REFRESH_LIMIT,
                            resize_poll_at,
                            resize_poll_remaining: SIZE_POLL_LIMIT,
                            previous_sample_at,
                            width_backing_size: None,
                            backs_motion: alpha >= 1.,
                            corner_radius: corner_radius.unwrap_or_default(),
                            panel: None,
                        }
                    });
                let was_resizing = source.width_backing_size.is_some();
                let request = capture_request(slice, &mut source.width_backing_size);
                if existed
                    && source.width_backing_size.is_none()
                    && let Some(actual) = existing_native
                        .iter()
                        .find(|w| w.id == slice.wsid && w.pid == slice.wid.pid)
                        .map(|w| w.frame)
                {
                    source.sync_native_frame(actual, slice.frame.size, now);
                }
                if !was_resizing && source.width_backing_size.is_some() && source.backs_motion {
                    self.captures.refresh_snapshot(request.window_id, request.process_id);
                }
                requests.push(request);
            }
        }
        self.underlays.retain(|space, _| scene.contains_key(space));
        self.strips.retain(scene);
        self.captures.set_sources(&requests)
    }

    fn poll_native_sizes(&mut self, scene: &Scene, now: Instant) {
        let mut due_wsids = Vec::new();
        for (&space, preview) in scene {
            for slice in &preview.slices {
                let Some(source) = self.sources.get(&(space, slice.wid, slice.wsid)) else {
                    continue;
                };
                let poll_due = source.resize_poll_at.is_some_and(|at| now >= at);
                let refresh_due = source.refresh_snapshot_at.is_some_and(|at| now >= at);
                if (poll_due || refresh_due) && source.width_backing_size.is_none() {
                    due_wsids.push(slice.wsid);
                }
            }
        }
        if due_wsids.is_empty() {
            return;
        }
        let native = window_server::get_windows(&due_wsids);
        for (&space, preview) in scene {
            for slice in &preview.slices {
                let Some(source) = self.sources.get_mut(&(space, slice.wid, slice.wsid)) else {
                    continue;
                };
                if source.width_backing_size.is_some() {
                    continue;
                }
                let poll_due = source.resize_poll_at.is_some_and(|at| now >= at);
                let refresh_due = source.refresh_snapshot_at.is_some_and(|at| now >= at);
                if !poll_due && !refresh_due {
                    continue;
                }
                if poll_due {
                    source.resize_poll_remaining = source.resize_poll_remaining.saturating_sub(1);
                    source.resize_poll_at = None;
                }
                if let Some(actual) = native
                    .iter()
                    .find(|w| w.id == slice.wsid && w.pid == slice.wid.pid)
                    .map(|w| w.frame)
                {
                    source.sync_native_frame(actual, slice.frame.size, now);
                }
                if refresh_due && source.take_due_refresh(now) {
                    self.captures.refresh_snapshot(slice.wsid.as_u32(), slice.wid.pid);
                }
            }
        }
    }

    fn next_size_deadline(&self) -> Option<Instant> {
        self.sources
            .values()
            .flat_map(|s| [s.resize_poll_at, s.refresh_snapshot_at])
            .flatten()
            .min()
    }

    fn render(
        &mut self,
        scene: &Scene,
        mtm: MainThreadMarker,
        tx: &Sender,
        gate: &StripGate,
        wake: &Arc<Notify>,
    ) -> PreviewResult<()> {
        let now = Instant::now();
        self.poll_native_sizes(scene, now);
        self.captures.pump()?;
        let converter =
            CoordinateConverter::from_height(CGDisplayBounds(CGMainDisplayID()).size.height);
        let mut needs_flush = false;
        let mut ack_epoch = 0u64;
        with_disabled_actions(|| {
            for (&space, preview) in scene {
                let slices = &preview.slices;
                let Some(first) = slices.first() else { continue };
                let Some(screen_frame) = converter.convert_rect(first.screen) else {
                    continue;
                };
                let moving = slices.iter().any(|s| s.in_motion);
                for slice in slices {
                    let source = self.sources.get_mut(&(space, slice.wid, slice.wsid)).unwrap();
                    if let Some(sample) =
                        self.captures.captured_frame(slice.wsid.as_u32()).filter(|sample| {
                            sample.process_id() == slice.wid.pid
                                && (sample.received_at() >= source.since
                                    || Some(sample.received_at()) == source.previous_sample_at)
                        })
                    {
                        let is_new = source
                            .sample
                            .as_ref()
                            .is_none_or(|prev| prev.received_at() != sample.received_at());
                        if is_new {
                            let live_native = sample.native_pixel_size().map(|(w, h)| {
                                CGSize::new(w as f64 / slice.scale, h as f64 / slice.scale)
                            });
                            match source.on_sample_arrival(live_native, now) {
                                SampleArrival::Discard { refresh_now } => {
                                    if refresh_now {
                                        self.captures
                                            .refresh_snapshot(slice.wsid.as_u32(), slice.wid.pid);
                                    }
                                }
                                SampleArrival::Accept => {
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
                            }
                        }
                    }
                }
                let strip_state = self.strips.update(
                    space,
                    preview,
                    &mut self.sources,
                    &converter,
                    mtm,
                    tx,
                    wake,
                );
                needs_flush |= strip_state.needs_flush;
                ack_epoch = ack_epoch.max(strip_state.ack_epoch);
                if strip_state.active {
                    if let Some(underlay) = self.underlays.get_mut(&space) {
                        if underlay.surface.window.isVisible() {
                            underlay.surface.window.orderOut(None);
                        }
                        underlay.handoff = None;
                    }
                    for slice in slices {
                        let source = self.sources.get_mut(&(space, slice.wid, slice.wsid)).unwrap();
                        if !strip_state.prepare_clips {
                            source.panel = None;
                            continue;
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
                    continue;
                }
                if !self.underlays.contains_key(&space)
                    && let Some(underlay) = Underlay::new(space, screen_frame, mtm)
                {
                    self.underlays.insert(space, underlay);
                }
                for slice in slices {
                    let source = self.sources.get_mut(&(space, slice.wid, slice.wsid)).unwrap();
                    if let Some(underlay) = self.underlays.get_mut(&space) {
                        if let Some(tile) = slice.backing {
                            if source.backs_motion
                                && let Some(sample) = &source.sample
                            {
                                underlay.draw(slice, tile, sample, source.corner_radius);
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
                            needs_flush = true;
                        } else if ack_epoch > 0 {
                            needs_flush = true;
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
        if needs_flush {
            CATransaction::flush();
        }
        if ack_epoch > 0 {
            gate.ack(ack_epoch);
        }
        Ok(())
    }
}

pub(crate) async fn run(mut scenes: watch::Receiver<Scene>, gate: Arc<StripGate>, tx: Sender) {
    struct GateGuard(Arc<StripGate>);
    impl Drop for GateGuard {
        fn drop(&mut self) { self.0.set_observer_active(false); }
    }
    let _gate_guard = GateGuard(Arc::clone(&gate));

    let mtm = MainThreadMarker::new().expect("scrolling previews require the main thread");
    let wake = Arc::new(Notify::new());
    let mut previews = None;
    let mut retry_timer = Timer::manual();
    let mut waiting_to_retry = false;
    let mut last_error = None;
    let mut scene = scenes.borrow_and_update().clone();
    let mut scene_changed = true;
    loop {
        if scene.is_empty() {
            previews = None;
            gate.set_observer_active(false);
            if waiting_to_retry {
                retry_timer.set_next_fire(Duration::MAX);
                waiting_to_retry = false;
            }
        } else if !waiting_to_retry {
            let active = match previews {
                Some(ref mut active) => Ok(active),
                None => {
                    scene_changed = true;
                    let pending = wake.clone();
                    PreviewCaptureSession::with_public_discovery(move || pending.notify_one()).map(
                        |captures| {
                            previews.insert(Previews {
                                strips: strip::Strips::default(),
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
                gate.set_observer_active(true);
                if scene_changed {
                    active.set_scene(&scene)?;
                }
                active.render(&scene, mtm, &tx, &gate, &wake)
            }) {
                Ok(()) => last_error = None,
                Err(error) => {
                    gate.set_observer_active(false);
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
                    previews = None;
                    retry_timer.set_next_fire(Duration::from_secs(5));
                    waiting_to_retry = true;
                }
            }
        } else {
            gate.set_observer_active(false);
        }
        let handoff = previews
            .as_ref()
            .and_then(|p| p.underlays.values().filter_map(|u| u.handoff).min())
            .into_iter()
            .chain(previews.as_ref().and_then(|p| p.strips.next_check()))
            .chain(previews.as_ref().and_then(Previews::next_size_deadline))
            .min();
        scene_changed = tokio::select! {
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
            display: 1,
            screen: wide,
            frame: narrow,
            backing: Some(Backing { frame: wide, crop: narrow }),
            clip: None,
            scale: 2.,
            in_motion: true,
            strip_eligible: false,
            strip_epoch: 0,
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
        assert_eq!(clipped.mode, CaptureMode::LiveMoving);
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
            display: 1,
            screen,
            frame: screen,
            backing: Some(Backing::whole(screen)),
            clip: None,
            scale: 1.,
            in_motion: false,
            strip_eligible: false,
            strip_epoch: 0,
        };
        let mut backing_size = None;
        let idle_without_strip = capture_request(&tile, &mut backing_size);
        tile.strip_eligible = true;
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
            (CaptureMode::LiveMoving, CaptureMode::LiveMoving)
        );
        assert_eq!(
            (idle.mode, outside.mode),
            (CaptureMode::Live, CaptureMode::Snapshot)
        );
        assert_eq!(idle_without_strip.mode, CaptureMode::Snapshot);
        assert!(idle.frame_interval > moving.frame_interval);
        assert!(clipped.priority > moving.priority && moving.priority > idle.priority);
        assert!(idle.priority > outside.priority && outside.priority < 0);

        tile.in_motion = false;
        tile.frame.origin.x = 925.;
        tile.backing = Some(Backing::whole(tile.frame));
        assert_eq!(
            capture_request(&tile, &mut backing_size).mode,
            CaptureMode::Snapshot
        );
    }

    #[test]
    fn tile_display_frame_preserves_shorter_native_height_without_stretching() {
        let slot = CGRect::new(CGPoint::new(416., 1120.), CGSize::new(973., 1129.));
        let native = CGRect::new(CGPoint::new(416., 1120.), CGSize::new(973., 713.));
        let displayed = tile_display_frame(slot, Some(native), Some(native.size));
        assert_eq!(displayed, native);

        // Moving horizontally keeps the tile's logical x while preserving its actual height.
        let scrolled = CGRect::new(CGPoint::new(200., 1120.), CGSize::new(973., 1129.));
        assert_eq!(
            tile_display_frame(scrolled, Some(native), Some(native.size)),
            CGRect::new(CGPoint::new(200., 1120.), CGSize::new(973., 713.))
        );

        // Normal full-height tiles follow the layout slot directly.
        let full = CGRect::new(CGPoint::new(0., 31.), CGSize::new(768., 1049.));
        assert_eq!(tile_display_frame(full, Some(full), Some(full.size)), full);
    }

    #[test]
    fn source_reschedules_refresh_when_native_size_settles_after_initial_capture() {
        let now = Instant::now();
        let initial = CGRect::new(CGPoint::new(100., 100.), CGSize::new(500., 500.));
        let target = CGRect::new(CGPoint::new(0., 31.), CGSize::new(768., 1049.));
        let mut source = Source {
            since: now,
            sample: None,
            sample_native_size: Some(initial.size),
            last_native_frame: Some(initial),
            needs_refresh_on_arrival: false,
            refresh_snapshot_at: None,
            refresh_in_flight: false,
            refresh_attempts_remaining: SIZE_REFRESH_LIMIT,
            resize_poll_at: Some(now + SIZE_POLL_INTERVAL),
            resize_poll_remaining: SIZE_POLL_LIMIT,
            previous_sample_at: None,
            width_backing_size: None,
            backs_motion: true,
            corner_radius: 0.,
            panel: None,
        };
        let later = now + SIZE_POLL_INTERVAL;
        source.sync_native_frame(target, target.size, later);
        assert!(source.needs_refresh_on_arrival);
        assert_eq!(source.refresh_snapshot_at, Some(later + SIZE_REFRESH_SETTLE));
        assert!(source.resize_poll_at.is_none());
        assert!(!source.has_fresh_sample_for(Some(target.size)));
    }

    #[test]
    fn mismatched_sample_refresh_fires_instead_of_rearming_forever() {
        let now = Instant::now();
        let stale = CGSize::new(2048., 1223.);
        let actual = CGRect::new(CGPoint::new(2047., 45.), CGSize::new(2048., 1285.));
        let mut source = Source {
            since: now,
            sample: None,
            sample_native_size: Some(stale),
            last_native_frame: Some(actual),
            needs_refresh_on_arrival: false,
            refresh_snapshot_at: None,
            refresh_in_flight: false,
            refresh_attempts_remaining: SIZE_REFRESH_LIMIT,
            resize_poll_at: None,
            resize_poll_remaining: SIZE_POLL_LIMIT,
            previous_sample_at: None,
            width_backing_size: None,
            backs_motion: true,
            corner_radius: 0.,
            panel: None,
        };

        // First sync detects the size mismatch and arms one settle deadline.
        source.sync_native_frame(actual, actual.size, now);
        let deadline = now + SIZE_REFRESH_SETTLE;
        assert_eq!(source.refresh_snapshot_at, Some(deadline));

        // Repeated scene syncs at the same native size must not push the deadline forward.
        let mid = now + Duration::from_millis(16);
        source.sync_native_frame(actual, actual.size, mid);
        assert_eq!(source.refresh_snapshot_at, Some(deadline));
        assert_eq!(source.since, now);

        // When poll_native_sizes runs at the deadline, syncing the unchanged native frame
        // must preserve the due deadline so take_due_refresh actually triggers refresh_snapshot.
        source.sync_native_frame(actual, actual.size, deadline);
        assert_eq!(source.refresh_snapshot_at, Some(deadline));
        assert!(source.take_due_refresh(deadline));
        assert!(source.refresh_snapshot_at.is_none());
        assert!(source.refresh_in_flight);
        assert_eq!(source.since, deadline);

        // Scene syncs while the refresh is in flight must not re-arm or advance `since`.
        let inflight = deadline + Duration::from_millis(10);
        source.sync_native_frame(actual, actual.size, inflight);
        assert!(source.refresh_snapshot_at.is_none());
        assert!(source.refresh_in_flight);
        assert_eq!(source.since, deadline);

        // Arrival of a matching-size sample clears in-flight state and restores retry budget.
        let arrived = deadline + Duration::from_millis(20);
        assert_eq!(
            source.on_sample_arrival(Some(actual.size), arrived),
            SampleArrival::Accept
        );
        assert!(source.refresh_snapshot_at.is_none());
        assert!(!source.refresh_in_flight);
        assert_eq!(source.sample_native_size, Some(actual.size));
        assert_eq!(source.refresh_attempts_remaining, SIZE_REFRESH_LIMIT);
    }

    #[test]
    fn matching_live_sample_clears_pending_refresh_deadline() {
        let now = Instant::now();
        let stale = CGSize::new(2048., 1223.);
        let actual = CGRect::new(CGPoint::new(2047., 45.), CGSize::new(2048., 1285.));
        let mut source = Source {
            since: now,
            sample: None,
            sample_native_size: Some(stale),
            last_native_frame: Some(actual),
            needs_refresh_on_arrival: false,
            refresh_snapshot_at: Some(now + SIZE_REFRESH_SETTLE),
            refresh_in_flight: false,
            refresh_attempts_remaining: SIZE_REFRESH_LIMIT,
            resize_poll_at: None,
            resize_poll_remaining: SIZE_POLL_LIMIT,
            previous_sample_at: None,
            width_backing_size: None,
            backs_motion: true,
            corner_radius: 0.,
            panel: None,
        };

        let arrived = now + Duration::from_millis(5);
        assert_eq!(
            source.on_sample_arrival(Some(actual.size), arrived),
            SampleArrival::Accept
        );
        assert!(source.refresh_snapshot_at.is_none());
        assert!(!source.refresh_in_flight);
        assert_eq!(source.sample_native_size, Some(actual.size));
    }

    #[test]
    fn repeated_mismatched_arrivals_stop_after_refresh_limit_until_size_changes() {
        let mut t = Instant::now();
        let stale = CGSize::new(2048., 1223.);
        let actual = CGRect::new(CGPoint::new(2047., 45.), CGSize::new(2048., 1285.));
        let mut source = Source {
            since: t,
            sample: None,
            sample_native_size: None,
            last_native_frame: Some(actual),
            needs_refresh_on_arrival: false,
            refresh_snapshot_at: None,
            refresh_in_flight: false,
            refresh_attempts_remaining: SIZE_REFRESH_LIMIT,
            resize_poll_at: None,
            resize_poll_remaining: SIZE_POLL_LIMIT,
            previous_sample_at: None,
            width_backing_size: None,
            backs_motion: true,
            corner_radius: 0.,
            panel: None,
        };

        for _ in 0..SIZE_REFRESH_LIMIT {
            assert_eq!(source.on_sample_arrival(Some(stale), t), SampleArrival::Accept);
            let deadline = source.refresh_snapshot_at.expect("refresh should be scheduled");
            t = deadline;
            source.sync_native_frame(actual, actual.size, t);
            assert!(source.take_due_refresh(t));
            t += Duration::from_millis(10);
        }

        // After exhausting retries, a mismatched arrival stops scheduling refreshes.
        assert_eq!(source.on_sample_arrival(Some(stale), t), SampleArrival::Accept);
        assert!(source.refresh_snapshot_at.is_none());
        source.sync_native_frame(actual, actual.size, t + Duration::from_millis(5));
        assert!(source.refresh_snapshot_at.is_none());

        // A real native size change resets the budget and schedules a new refresh.
        let resized = CGRect::new(CGPoint::new(0., 45.), CGSize::new(1024., 1285.));
        let t_resize = t + Duration::from_millis(20);
        source.sync_native_frame(resized, resized.size, t_resize);
        assert_eq!(source.refresh_attempts_remaining, SIZE_REFRESH_LIMIT);
        assert_eq!(source.refresh_snapshot_at, Some(t_resize + SIZE_REFRESH_SETTLE));
    }

    #[test]
    fn contents_rect_flips_padded_top_left_uv_for_unflipped_underlay_layers() {
        let wide = CGRect::new(CGPoint::new(0., 31.), CGSize::new(1920., 1049.));
        let right_half = CGRect::new(CGPoint::new(960., 31.), CGSize::new(960., 1049.));
        let backing = Backing { frame: wide, crop: right_half };
        // Aspect-fit snapshot of a wide window in a half-width buffer leaves bottom transparent padding.
        let padded_uv = [0.0, 0.0, 1.0, 0.5];

        let unflipped = contents_rect(padded_uv, backing, false);
        assert_eq!(
            unflipped,
            CGRect::new(CGPoint::new(0.5, 0.5), CGSize::new(0.5, 0.5))
        );

        let flipped = contents_rect(padded_uv, backing, true);
        assert_eq!(
            flipped,
            CGRect::new(CGPoint::new(0.5, 0.0), CGSize::new(0.5, 0.5))
        );
    }

    #[test]
    fn backing_for_sample_aligns_cropped_resize_backing_without_stretching() {
        let wide = CGRect::new(CGPoint::new(0., 31.), CGSize::new(1920., 1049.));
        let right_half = CGRect::new(CGPoint::new(960., 31.), CGSize::new(960., 1049.));
        let right_backing = Backing { frame: wide, crop: right_half };

        // Growing from 50% -> 100% starts with a 960x1049 snapshot: keep it 1:1 instead of stretching 2x.
        let grow = backing_for_sample(right_backing, (1920, 2098), [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(grow, Backing::whole(right_half));

        // Shrinking from 100% -> 50% starts with a 1920x1049 snapshot: crop its right half 1:1.
        let shrink = backing_for_sample(right_backing, (3840, 2098), [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(shrink, right_backing);

        // Mid-shrink aspect-fitted snapshot (e.g. 1536pt wide in a 960pt buffer -> uv_h = 960/1536 = 0.625).
        let mid_shrink = backing_for_sample(right_backing, (1920, 2098), [0.0, 0.0, 1.0, 0.625]);
        assert!((mid_shrink.frame.origin.x - (1920. - 1536.)).abs() < 1e-6);
        assert!((mid_shrink.frame.size.width - 1536.).abs() < 1e-6);
        assert_eq!(mid_shrink.crop, right_half);

        // Left-anchored grow keeps the narrow 50% snapshot 1:1 on the left.
        let left_half = CGRect::new(CGPoint::new(0., 31.), CGSize::new(960., 1049.));
        let left_backing = Backing { frame: wide, crop: left_half };
        assert_eq!(
            backing_for_sample(left_backing, (1920, 2098), [0.0, 0.0, 1.0, 1.0]),
            Backing::whole(left_half)
        );
    }

    #[test]
    fn shrinking_width_toggle_pins_wide_snapshot_resolution() {
        let wide = CGRect::new(CGPoint::ZERO, CGSize::new(1920., 1049.));
        let narrow = CGRect::new(CGPoint::new(960., 0.), CGSize::new(960., 1049.));
        let mut slice = Slice {
            wid: WindowId::new(1, 1),
            wsid: WindowServerId::new(1),
            display: 1,
            screen: wide,
            frame: wide,
            backing: Some(Backing { frame: wide, crop: narrow }),
            clip: None,
            scale: 2.,
            in_motion: true,
            strip_eligible: false,
            strip_epoch: 0,
        };
        let mut backing_size = None;
        let shrink = capture_request(&slice, &mut backing_size);
        assert_eq!(shrink.mode, CaptureMode::Snapshot);
        assert_eq!(shrink.resolution, CaptureResolution::Exact {
            width: 3840,
            height: 2098
        });
        // Subsequent intermediate shrink widths and reversals reuse the same pinned snapshot.
        slice.frame = CGRect::new(CGPoint::new(500., 0.), CGSize::new(1420., 1049.));
        assert_eq!(capture_request(&slice, &mut backing_size), shrink);
    }
}
