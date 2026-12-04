// Modified by kdnk for wm on 2026-12-05. Original attribution is preserved in LICENSE.
use std::collections::BTreeMap;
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
    NSBackingStoreType, NSColor, NSEvent, NSPanel, NSView, NSWindowCollectionBehavior,
    NSWindowOrderingMode, NSWindowStyleMask,
};
use objc2_core_foundation::{CGPoint, CGRect};
use objc2_core_graphics::{CGDisplayBounds, CGMainDisplayID};
use objc2_foundation::NSObjectProtocol;
use tokio::sync::{Notify, watch};

use crate::actor::app::WindowId;
use crate::actor::reactor::{Event, Sender};
use crate::actor::scrolling_preview::{Scene, Slice};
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

struct Panel {
    window: Retained<NSPanel>,
    pixels: PreviewLayer,
}

impl Panel {
    fn new(slice: &Slice, frame: CGRect, mtm: MainThreadMarker, tx: &Sender) -> Self {
        let window = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            frame,
            NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
            NSBackingStoreType::Buffered,
            false,
        );
        unsafe { window.setReleasedWhenClosed(false) };
        window.setOpaque(false);
        window.setHasShadow(false);
        window.setHidesOnDeactivate(false);
        window.setFloatingPanel(false);
        if let Some(level) = window_server::window_level(slice.wsid.as_u32()) {
            window.setLevel(level);
        }
        window.setMovable(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setBecomesKeyOnlyIfNeeded(true);
        window.setExcludedFromWindowsMenu(true);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::Stationary | NSWindowCollectionBehavior::IgnoresCycle,
        );
        let view: Retained<SliceView> = unsafe {
            msg_send![super(SliceView::alloc(mtm).set_ivars((slice.wid, tx.clone()))), initWithFrame: CGRect::new(CGPoint::ZERO, frame.size)]
        };
        view.setWantsLayer(true);
        window.setContentView(Some(&view));
        let root = view.layer().expect("layer-backed scrolling preview");
        root.setMasksToBounds(true);
        let pixels = PreviewLayer::new();
        root.addSublayer(pixels.layer());
        Self { window, pixels }
    }

    fn present(
        &mut self,
        frame: CGRect,
        clip: CGRect,
        slice: &Slice,
        sample: Option<&PreviewSurfaceFrame>,
    ) {
        with_disabled_actions(|| {
            if self.window.frame() != frame {
                self.window.setFrame_display(frame, false);
            }
            if let Some(sample) = sample {
                self.pixels.set_surface_frame(sample);
            }
            let layer = self.pixels.layer();
            if layer.contentsScale() != slice.scale {
                layer.setContentsScale(slice.scale);
            }
            let image_frame = CGRect::new(
                CGPoint::new(
                    slice.frame.origin.x - clip.origin.x,
                    clip.max().y - slice.frame.max().y,
                ),
                slice.frame.size,
            );
            if layer.frame() != image_frame {
                layer.setFrame(image_frame);
            }
        });
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.window.orderOut(None);
        self.window.close();
    }
}

struct Source {
    since: Instant,
    panel: Option<Panel>,
}

struct Previews {
    captures: PreviewCaptureSession,
    sources: BTreeMap<(SpaceId, WindowId, WindowServerId), Source>,
}

impl Previews {
    fn set_scene(&mut self, scene: &Scene) -> PreviewResult<()> {
        let mut requests = Vec::new();
        for (&space, slices) in scene {
            for slice in slices {
                self.sources.entry((space, slice.wid, slice.wsid)).or_insert_with(|| Source {
                    since: Instant::now(),
                    panel: None,
                });
                requests.push(PreviewSource {
                    window_id: slice.wsid.as_u32(),
                    process_id: slice.wid.pid,
                    mode: if slice.clip.is_some() || slice.in_motion {
                        CaptureMode::Live
                    } else {
                        CaptureMode::Snapshot
                    },
                    resolution: CaptureResolution::Exact {
                        width: (slice.frame.size.width * slice.scale).round().max(1.) as usize,
                        height: (slice.frame.size.height * slice.scale).round().max(1.) as usize,
                    },
                    priority: i32::from(slice.clip.is_some()),
                    frame_interval: Duration::from_secs_f64(1. / 60.),
                });
            }
        }
        self.sources.retain(|(space, wid, wsid), _| {
            scene
                .get(space)
                .is_some_and(|slices| slices.iter().any(|s| s.wid == *wid && s.wsid == *wsid))
        });
        self.captures.set_sources(&requests)
    }

    fn render(&mut self, scene: &Scene, mtm: MainThreadMarker, tx: &Sender) -> PreviewResult<()> {
        self.captures.pump()?;
        let converter =
            CoordinateConverter::from_height(CGDisplayBounds(CGMainDisplayID()).size.height);
        for (&space, slices) in scene {
            for slice in slices {
                let source = self.sources.get_mut(&(space, slice.wid, slice.wsid)).unwrap();
                let Some(clip) = slice.clip else {
                    source.panel = None;
                    continue;
                };
                let sample = self.captures.captured_frame(slice.wsid.as_u32()).filter(|sample| {
                    sample.process_id() == slice.wid.pid && sample.received_at() >= source.since
                });
                let Some(frame) = converter.convert_rect(clip) else {
                    continue;
                };
                let is_new = source.panel.is_none();
                if is_new && sample.is_none() {
                    continue;
                }
                let panel = source.panel.get_or_insert_with(|| Panel::new(slice, frame, mtm, tx));
                panel.present(frame, clip, slice, sample.as_ref());
                if !panel.pixels.has_frame() {
                    source.panel = None;
                    continue;
                }
                if is_new {
                    let id = WindowServerId::new(panel.window.windowNumber() as u32);
                    if window_server::move_window_to_space(id, space).is_err() {
                        source.panel = None;
                        continue;
                    }
                    panel.window.orderWindow_relativeTo(
                        NSWindowOrderingMode::Above,
                        slice.wsid.as_u32() as isize,
                    );
                }
            }
        }
        Ok(())
    }
}

pub(crate) async fn run(mut scenes: watch::Receiver<Scene>, tx: Sender) {
    let mtm = MainThreadMarker::new().expect("scrolling previews require the main thread");
    let wake = Arc::new(Notify::new());
    let mut previews = None;
    let mut retry_timer = Timer::manual();
    let mut waiting_to_retry = false;
    let mut last_error = None;
    let mut scene = scenes.borrow_and_update().clone();
    let mut scene_changed = true;
    loop {
        if scene.values().all(Vec::is_empty) {
            previews = None;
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
                    PreviewCaptureSession::new(move || pending.notify_one()).map(|captures| {
                        previews.insert(Previews {
                            captures,
                            sources: BTreeMap::new(),
                        })
                    })
                }
            };
            match active.and_then(|active| {
                if scene_changed {
                    active.set_scene(&scene)?;
                }
                active.render(&scene, mtm, &tx)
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
                    previews = None;
                    retry_timer.set_next_fire(Duration::from_secs(5));
                    waiting_to_retry = true;
                }
            }
        }
        scene_changed = tokio::select! {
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
