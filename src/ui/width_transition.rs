// Modified by kdnk for wm on 2026-12-05. Original attribution is preserved in LICENSE.
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use cgs::compositor::preview::{PreviewLayer, PreviewSurfaceFrame};
use cgs::compositor::with_disabled_actions;
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSNormalWindowLevel, NSView, NSWindowOrderingMode};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGColor, CGDisplayBounds, CGMainDisplayID, CGRectUnion};
use objc2_foundation::{NSNumber, NSString};
use objc2_quartz_core::{
    CABasicAnimation, CALayer, CAMediaTiming, CAMediaTimingFunction, CATransaction,
};

use super::scrolling_preview::Surface;
use crate::actor::app::WindowId;
use crate::actor::scrolling_preview::{WidthPlan, WidthTile};
use crate::actor::window_borders::Publisher as BorderPublisher;
use crate::sys::geometry::{CGRectExt, IsWithin};
use crate::sys::screen::CoordinateConverter;
use crate::sys::window_server::{self, OnScreenWindow, WindowServerId};

struct StripImage {
    strips: [PreviewLayer; 3],
    sample: Option<(PreviewSurfaceFrame, f64)>,
}

impl StripImage {
    fn new(parent: &CALayer, scale: f64) -> Self {
        let strips = std::array::from_fn(|_| {
            let pixels = PreviewLayer::new();
            pixels.layer().setAnchorPoint(CGPoint::ZERO);
            pixels.layer().setContentsScale(scale);
            parent.addSublayer(pixels.layer());
            pixels
        });
        Self { strips, sample: None }
    }

    fn crop(&mut self, edge: f64) {
        let Some((sample, sample_width)) = &self.sample else {
            return;
        };
        let [x, y, width, height] = sample.texture_coordinates().map(f64::from);
        for (pixels, (start, length)) in self.strips.iter_mut().zip(strips(*sample_width, edge)) {
            pixels.set_surface_frame(sample);
            pixels.layer().setContentsRect(CGRect::new(
                CGPoint::new(x + width * start / sample_width, y),
                CGSize::new(width * length / sample_width, height),
            ));
        }
    }
}

struct Tile {
    owner: WindowId,
    layer: Retained<CALayer>,
    source: StripImage,
    endpoint: StripImage,
    edge_width: f64,
    border: Retained<CALayer>,
}

impl Tile {
    fn new(tile: &WidthTile, plan: &WidthPlan, sample: &PreviewSurfaceFrame) -> Option<Self> {
        let layer = CALayer::layer();
        layer.setAnchorPoint(CGPoint::ZERO);
        layer.setFrame(panel_frame(tile.from, plan.screen));
        let sample_width = sample
            .native_pixel_size()
            .map_or(tile.from.size.width, |size| size.0 as f64 / plan.scale);
        let narrow = tile.from.size.width.min(tile.to.size.width).min(sample_width);
        let edge_width = edge_width(narrow, plan.scale);
        // Keep the original pixels under the endpoint sample until the live window takes over.
        let mut source = StripImage::new(&layer, plan.scale);
        source.sample = Some((sample.clone(), sample_width));
        source.crop(edge_width);
        if source.strips.iter().any(|pixels| !pixels.has_frame()) {
            return None;
        }
        let endpoint = StripImage::new(&layer, plan.scale);
        let border = CALayer::layer();
        border.setAnchorPoint(CGPoint::ZERO);
        border.setContentsScale(plan.scale);
        layer.addSublayer(&border);
        let drawing = Self {
            owner: tile.wid,
            layer,
            source,
            endpoint,
            border,
            edge_width,
        };
        for image in [&drawing.source, &drawing.endpoint] {
            for (pixels, (x, width)) in
                image.strips.iter().zip(strips(tile.from.size.width, edge_width))
            {
                pixels.layer().setFrame(CGRect::new(
                    CGPoint::new(x, 0.),
                    CGSize::new(width, tile.from.size.height),
                ));
            }
        }
        Some(drawing)
    }

    fn resize_strips(
        &mut self,
        from: CGRect,
        to: CGRect,
        scale: f64,
        duration: f64,
        easing: &CAMediaTimingFunction,
    ) {
        let cap = edge_width(from.size.width.min(to.size.width), scale);
        if cap < self.edge_width {
            self.edge_width = cap;
            self.source.crop(cap);
            self.endpoint.crop(cap);
        }
        for image in [&self.source, &self.endpoint] {
            for ((pixels, (x0, w0)), (x1, w1)) in image
                .strips
                .iter()
                .zip(strips(from.size.width, self.edge_width))
                .zip(strips(to.size.width, self.edge_width))
            {
                let layer = pixels.layer();
                layer.setFrame(CGRect::new(
                    CGPoint::new(x1, 0.),
                    CGSize::new(w1, to.size.height),
                ));
                animate_scalar(layer, "position.x", x0, x1, duration, easing);
                animate_scalar(layer, "bounds.size.width", w0, w1, duration, easing);
            }
        }
    }

    fn outline(
        &self,
        style: Option<(f64, u32)>,
        from: CGRect,
        to: CGRect,
        duration: f64,
        easing: &CAMediaTimingFunction,
    ) {
        let Some((width, color)) = style else {
            self.border.setHidden(true);
            return;
        };
        let [alpha, red, green, blue] = color.to_be_bytes().map(|v| f64::from(v) / 255.);
        self.border.setHidden(false);
        self.border.setBorderColor(Some(&CGColor::new_srgb(red, green, blue, alpha)));
        self.border.setCornerRadius(9. + width);
        self.border.setBorderWidth(width);
        self.border.setFrame(CGRect::new(
            CGPoint::new(-width, -width),
            CGSize::new(to.size.width + 2. * width, to.size.height + 2. * width),
        ));
        animate_scalar(
            &self.border,
            "bounds.size.width",
            from.size.width + 2. * width,
            to.size.width + 2. * width,
            duration,
            easing,
        );
    }
}

pub(super) struct WidthOverlay {
    surface: Surface,
    tiles: BTreeMap<WindowServerId, Tile>,
    awaiting_paint: BTreeSet<WindowServerId>,
    target: WidthPlan,
    ends: Instant,
    turn: Option<Instant>,
}

impl WidthOverlay {
    pub(super) fn new(
        plan: &WidthPlan,
        first: Option<(&WidthPlan, Duration)>,
        samples: &[(WindowServerId, PreviewSurfaceFrame)],
        mtm: MainThreadMarker,
        borders: &BorderPublisher,
    ) -> Option<Self> {
        let display = CGDisplayBounds(plan.display);
        if display.intersection(&plan.screen).is_empty() {
            tracing::debug!("Width transition display is no longer available");
            return None;
        }
        let converter =
            CoordinateConverter::from_height(CGDisplayBounds(CGMainDisplayID()).size.height);
        let frame = converter.convert_rect(plan.screen)?;
        let view =
            NSView::initWithFrame(NSView::alloc(mtm), CGRect::new(CGPoint::ZERO, frame.size));
        let surface = Surface::new(frame, &view, NSNormalWindowLevel, mtm);
        surface.window.setIgnoresMouseEvents(true);
        let mut overlay = Self {
            surface,
            tiles: BTreeMap::new(),
            awaiting_paint: BTreeSet::new(),
            target: plan.clone(),
            ends: Instant::now(),
            turn: None,
        };
        if !overlay.prepare(plan, samples) {
            return None;
        }
        let outbound = first.and_then(|(first, dwell)| {
            (overlay.compatible(first)
                && first
                    .tiles
                    .iter()
                    .any(|old| plan.tiles.iter().any(|new| new.wid == old.wid && new.to != old.to)))
            .then(|| first_leg_duration(dwell, plan.duration).map(|delay| (first, delay)))
            .flatten()
        });
        let (initial, turn) = outbound.map_or((plan, None), |(first, delay)| (first, Some(delay)));
        if !overlay.order(initial) {
            return None;
        }
        overlay.draw(initial, borders, plan.duration);
        overlay.set_target(plan);
        let now = Instant::now();
        overlay.ends = now + plan.duration;
        overlay.turn = turn.map(|delay| now + delay);
        Some(overlay)
    }

    /// Preserve the layers already on screen, including their current animated geometry.
    pub(super) fn retarget(&mut self, plan: &WidthPlan, borders: &BorderPublisher) -> bool {
        self.turn = None;
        if !self.compatible(plan) || !self.order(plan) {
            return false;
        }
        self.draw(plan, borders, plan.duration);
        self.set_target(plan);
        self.ends = Instant::now() + plan.duration;
        true
    }

    fn compatible(&self, plan: &WidthPlan) -> bool {
        self.target.display == plan.display
            && self.target.screen == plan.screen
            && self.target.scale == plan.scale
            && plan.tiles.iter().all(|tile| {
                self.tiles.get(&tile.wsid).is_some_and(|drawing| drawing.owner == tile.wid)
            })
    }

    pub(super) fn advance(&mut self, borders: &BorderPublisher) {
        let now = Instant::now();
        if self.turn.is_some_and(|turn| now >= turn) {
            self.turn = None;
            let latest = self.target.clone();
            self.draw(&latest, borders, self.ends.saturating_duration_since(now));
        }
    }

    fn order(&self, plan: &WidthPlan) -> bool {
        let windows = window_server::on_screen_windows_front_to_back();
        let Some(anchor) = stacking_anchor(plan, &windows) else {
            return false;
        };
        with_disabled_actions(|| {
            for (index, window) in windows.iter().enumerate() {
                if let Some(tile) = self.tiles.get(&window.id) {
                    tile.layer.setZPosition((windows.len() - index) as f64);
                }
            }
        });
        self.surface
            .window
            .orderWindow_relativeTo(NSWindowOrderingMode::Above, anchor.as_u32() as isize);
        if !self.surface.window.isVisible() || !self.surface.window.isOnActiveSpace() {
            tracing::debug!("Width transition panel could not be ordered on the visible space");
            return false;
        }
        self.surface.window.displayIfNeeded();
        true
    }

    fn prepare(
        &mut self,
        plan: &WidthPlan,
        samples: &[(WindowServerId, PreviewSurfaceFrame)],
    ) -> bool {
        for tile in &plan.tiles {
            let Some((_, sample)) = samples.iter().find(|(wsid, sample)| {
                *wsid == tile.wsid
                    && sample.process_id() == tile.wid.pid
                    && sample.window_id() == wsid.as_u32()
            }) else {
                tracing::debug!(
                    wsid = tile.wsid.as_u32(),
                    "Width transition has no matching window capture"
                );
                return false;
            };
            let Some(drawing) = with_disabled_actions(|| Tile::new(tile, plan, sample)) else {
                tracing::debug!(
                    wsid = tile.wsid.as_u32(),
                    "Width transition sample has no presentable surface"
                );
                return false;
            };
            self.surface.root.addSublayer(&drawing.layer);
            self.tiles.insert(tile.wsid, drawing);
        }
        true
    }

    fn draw(&mut self, plan: &WidthPlan, borders: &BorderPublisher, duration: Duration) {
        let duration = duration.as_secs_f64();
        let easing = CAMediaTimingFunction::functionWithControlPoints(0.2, 0.62, 0.28, 1.);
        with_disabled_actions(|| {
            for (wsid, drawing) in &mut self.tiles {
                let Some(tile) = plan.tiles.iter().find(|tile| tile.wsid == *wsid) else {
                    drawing.layer.setHidden(true);
                    continue;
                };
                let layer = &drawing.layer;
                let displayed = unsafe { layer.presentationLayer() };
                let from = if layer.isHidden() {
                    panel_frame(tile.from, plan.screen)
                } else {
                    displayed.as_deref().unwrap_or(layer).frame()
                };
                layer.setHidden(false);
                let to = panel_frame(tile.to, plan.screen);
                layer.setFrame(to);
                drawing.outline(borders.width_style(tile.wsid), from, to, duration, &easing);
                animate_scalar(
                    layer,
                    "position.x",
                    from.origin.x,
                    to.origin.x,
                    duration,
                    &easing,
                );
                animate_scalar(
                    layer,
                    "bounds.size.width",
                    from.size.width,
                    to.size.width,
                    duration,
                    &easing,
                );
                drawing.resize_strips(from, to, plan.scale, duration, &easing);
            }
        });
        CATransaction::flush();
    }

    fn set_target(&mut self, plan: &WidthPlan) {
        self.awaiting_paint = plan
            .visible_tiles()
            .filter(|tile| {
                tile.from.size.width != tile.to.size.width
                    && !tile.to.intersection(&plan.screen).is_empty()
            })
            .map(|tile| tile.wsid)
            .collect();
        self.target = plan.clone();
    }

    pub(super) fn needs_endpoint(&self, wsid: WindowServerId) -> bool {
        self.awaiting_paint.contains(&wsid)
    }

    pub(super) fn update_endpoint(
        &mut self,
        wsid: WindowServerId,
        sample: &PreviewSurfaceFrame,
    ) -> bool {
        if !self.needs_endpoint(wsid) {
            return false;
        }
        let Some(tile) = self.target.visible_tiles().find(|t| t.wsid == wsid) else {
            return false;
        };
        if sample.window_id() != wsid.as_u32()
            || sample.process_id() != tile.wid.pid
            || !matches_native_size(
                sample.native_pixel_size(),
                tile.native_to.size,
                self.target.scale,
            )
        {
            return false;
        }
        if Instant::now() < self.ends {
            let drawing = self.tiles.get_mut(&wsid).expect("visible width transition tile");
            drawing.endpoint.sample = Some((sample.clone(), tile.native_to.size.width));
            with_disabled_actions(|| drawing.endpoint.crop(drawing.edge_width));
        }
        self.awaiting_paint.remove(&wsid);
        true
    }

    pub(super) fn finished(&self) -> bool {
        let now = Instant::now();
        if self.turn.is_some() || now < self.ends {
            return false;
        }
        if now >= self.ends + Duration::from_millis(160) {
            tracing::debug!("Width transition handed off at its native placement deadline");
            return true;
        }
        if !self.awaiting_paint.is_empty() {
            return false;
        }
        let windows = window_server::on_screen_windows_front_to_back();
        self.target
            .visible_tiles()
            .filter(|tile| !self.target.screen.intersection(&tile.to).is_empty())
            .all(|tile| {
                windows.iter().any(|window| {
                    window.id == tile.wsid && window.frame.is_within(1.01, tile.native_to)
                })
            })
    }
}

// Reserve at least as much time for the return leg as for the outbound leg.
fn first_leg_duration(dwell: Duration, duration: Duration) -> Option<Duration> {
    let delay = dwell.min(duration / 2);
    (!delay.is_zero()).then_some(delay)
}

fn matches_native_size(pixels: Option<(usize, usize)>, size: CGSize, scale: f64) -> bool {
    pixels.is_some_and(|(width, height)| {
        (width as f64 - size.width * scale).abs() <= 1.
            && (height as f64 - size.height * scale).abs() <= 1.
    })
}

fn edge_width(narrow_width: f64, scale: f64) -> f64 {
    (narrow_width * 0.45 * scale).floor() / scale
}

fn strips(width: f64, edge: f64) -> [(f64, f64); 3] {
    [(0., edge), (edge, width - edge * 2.), (width - edge, edge)]
}

fn panel_frame(frame: CGRect, screen: CGRect) -> CGRect {
    CGRect::new(
        CGPoint::new(frame.origin.x - screen.origin.x, screen.max().y - frame.max().y),
        frame.size,
    )
}

fn intersects_motion(tile: &WidthTile, screen: CGRect, frame: CGRect) -> bool {
    !CGRectUnion(tile.from, tile.to)
        .intersection(&screen)
        .intersection(&frame)
        .is_empty()
}

fn stacking_anchor(plan: &WidthPlan, windows: &[OnScreenWindow]) -> Option<WindowServerId> {
    let mut affected = windows.iter().enumerate().filter(|(_, window)| {
        window.layer == NSNormalWindowLevel as i32
            && plan.visible_tiles().any(|tile| tile.wsid == window.id)
    });
    let Some((first, front)) = affected.next() else {
        tracing::debug!("Width transition has no visible normal-level window");
        return None;
    };
    let last = affected.last().map_or(first, |(i, _)| i);
    for (index, window) in windows[first..last].iter().enumerate() {
        if window.pid == std::process::id() as i32
            || window.layer != NSNormalWindowLevel as i32
            || plan.visible_tiles().any(|tile| tile.wsid == window.id)
        {
            continue;
        }
        if windows[first + index + 1..=last].iter().any(|below| {
            plan.visible_tiles().any(|tile| {
                tile.wsid == below.id && intersects_motion(tile, plan.screen, window.frame)
            })
        }) {
            tracing::debug!(
                wsid = window.id.as_u32(),
                "Width transition would obscure an interleaved window"
            );
            return None;
        }
    }
    Some(front.id)
}

fn animate_scalar(
    layer: &CALayer,
    key: &str,
    from: f64,
    to: f64,
    duration: f64,
    easing: &CAMediaTimingFunction,
) {
    let key = NSString::from_str(key);
    if from == to || duration == 0. {
        layer.removeAnimationForKey(&key);
        return;
    }
    let movement = CABasicAnimation::animationWithKeyPath(Some(&key));
    unsafe {
        movement.setFromValue(Some(&NSNumber::new_f64(from)));
        movement.setToValue(Some(&NSNumber::new_f64(to)));
    }
    movement.setDuration(duration);
    movement.setTimingFunction(Some(easing));
    layer.addAnimation_forKey(&movement, Some(&key));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actor::app::WindowId;

    fn rect(x: f64, width: f64) -> CGRect {
        CGRect::new(CGPoint::new(x, 40.0), CGSize::new(width, 600.0))
    }

    #[test]
    fn cold_reversal_preserves_input_spacing_and_a_return_leg() {
        let ms = Duration::from_millis;
        assert_eq!(first_leg_duration(ms(62), ms(240)), Some(ms(62)));
        assert_eq!(first_leg_duration(ms(300), ms(240)), Some(ms(120)));
        assert_eq!(first_leg_duration(ms(0), ms(240)), None);
    }

    #[test]
    fn both_edges_keep_their_native_pixels_through_a_width_reversal() {
        let narrow = 960.;
        let wide = 1920.;
        let cap = edge_width(narrow, 2.);
        for source in [narrow, wide] {
            let crops = strips(source, cap);
            for visible in [narrow, 1552.5, 1221., wide] {
                let frames = strips(visible, cap);
                for (strip, x) in [(0, 24.), (2, source - 280.)] {
                    let local = (x - crops[strip].0) / crops[strip].1;
                    let drawn_x = frames[strip].0 + local * frames[strip].1;
                    assert_eq!(frames[strip].1, crops[strip].1);
                    assert_eq!(
                        drawn_x,
                        if strip == 0 {
                            x
                        } else {
                            visible - (source - x)
                        }
                    );
                }
                assert_eq!(frames[1].0 + frames[1].1, frames[2].0);
            }
        }
    }

    #[test]
    fn an_old_half_width_frame_cannot_end_a_full_width_transition() {
        let target = CGSize::new(1920.0, 1048.5);
        assert!(!matches_native_size(Some((1920, 2097)), target, 2.));
        assert!(!matches_native_size(None, target, 2.));
        assert!(matches_native_size(Some((3840, 2098)), target, 2.));
    }

    #[test]
    fn a_window_between_two_tiles_remains_visible_when_the_edge_moves_across_it() {
        let tile = |id, from, to| WidthTile {
            wid: WindowId::new(10, id),
            wsid: WindowServerId::new(id),
            from,
            to,
            native_to: to,
        };
        let left = tile(1, rect(0., 300.), rect(-300., 300.));
        let right = tile(2, rect(300., 300.), rect(0., 600.));
        let plan = WidthPlan {
            display: 1,
            scale: 2.,
            duration: Duration::from_millis(200),
            screen: rect(0., 600.),
            tiles: vec![left, right],
        };
        let window = |id, x, width| OnScreenWindow {
            id: WindowServerId::new(id),
            pid: 10,
            frame: rect(x, width),
            layer: NSNormalWindowLevel as i32,
        };
        let mut stack = [
            window(1, 0., 300.),
            window(3, 340., 80.),
            window(2, 300., 300.),
        ];
        assert_eq!(stacking_anchor(&plan, &stack), None);
        stack.swap(0, 1);
        assert_eq!(stacking_anchor(&plan, &stack), Some(WindowServerId::new(1)));
        stack.swap(0, 1);
        stack[1].frame = rect(710., 120.);
        assert_eq!(stacking_anchor(&plan, &stack), Some(WindowServerId::new(1)));
    }
}
