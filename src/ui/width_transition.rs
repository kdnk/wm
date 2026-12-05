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

struct TileImage {
    leading_clip: Retained<CALayer>,
    leading: PreviewLayer,
    trailing: PreviewLayer,
    texture: Option<([f64; 4], CGSize)>,
}

impl TileImage {
    fn new(parent: &CALayer, scale: f64) -> Self {
        let leading_clip = CALayer::layer();
        leading_clip.setAnchorPoint(CGPoint::ZERO);
        leading_clip.setMasksToBounds(true);
        parent.addSublayer(&leading_clip);
        let leading = PreviewLayer::new();
        let trailing = PreviewLayer::new();
        for pixels in [&leading, &trailing] {
            pixels.layer().setAnchorPoint(CGPoint::ZERO);
            pixels.layer().setContentsScale(scale);
        }
        leading_clip.addSublayer(leading.layer());
        parent.addSublayer(trailing.layer());
        Self {
            leading_clip,
            leading,
            trailing,
            texture: None,
        }
    }

    fn set_sample(
        &mut self,
        frame: &PreviewSurfaceFrame,
        texture: [f64; 4],
        size: CGSize,
        edge: f64,
    ) {
        self.leading.set_surface_frame(frame);
        self.trailing.set_surface_frame(frame);
        self.set_texture_geometry(texture, size, edge);
    }

    fn set_texture_geometry(&mut self, texture: [f64; 4], size: CGSize, edge: f64) {
        self.leading.layer().setFrame(CGRect::new(CGPoint::ZERO, size));
        self.texture = Some((texture, size));
        self.crop_trailing(edge);
    }

    fn crop_trailing(&self, edge: f64) {
        let Some(([x, y, width, height], size)) = self.texture else {
            return;
        };
        let fraction = edge / size.width;
        self.trailing.layer().setContentsRect(CGRect::new(
            CGPoint::new(x + width * (1. - fraction), y),
            CGSize::new(width * fraction, height),
        ));
    }

    fn resize(
        &self,
        from: CGRect,
        to: CGRect,
        edge: f64,
        duration: f64,
        easing: &CAMediaTimingFunction,
    ) {
        let split = |frame: CGRect| frame.size.width - edge;
        self.leading_clip.setFrame(CGRect::new(
            CGPoint::ZERO,
            CGSize::new(split(to), to.size.height),
        ));
        self.trailing.layer().setFrame(CGRect::new(
            CGPoint::new(split(to), 0.),
            CGSize::new(edge, to.size.height),
        ));
        animate_scalar(
            &self.leading_clip,
            "bounds.size.width",
            split(from),
            split(to),
            duration,
            easing,
        );
        animate_scalar(
            self.trailing.layer(),
            "position.x",
            split(from),
            split(to),
            duration,
            easing,
        );
    }
}

struct Tile {
    owner: WindowId,
    layer: Retained<CALayer>,
    source: TileImage,
    wider: TileImage,
    sample_width: f64,
    rejected_width_sample: Option<(usize, usize)>,
    edge: f64,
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
        let edge = edge_width(
            tile.from.size.width.min(tile.to.size.width).min(sample_width),
            plan.scale,
        );
        let mut source = TileImage::new(&layer, plan.scale);
        source.set_sample(
            sample,
            sample.texture_coordinates().map(f64::from),
            CGSize::new(sample_width, tile.from.size.height),
            edge,
        );
        if !source.leading.has_frame() || !source.trailing.has_frame() {
            return None;
        }
        let wider = TileImage::new(&layer, plan.scale);
        let border = CALayer::layer();
        border.setAnchorPoint(CGPoint::ZERO);
        border.setContentsScale(plan.scale);
        layer.addSublayer(&border);
        Some(Self {
            owner: tile.wid,
            layer,
            source,
            wider,
            sample_width,
            rejected_width_sample: None,
            edge,
            border,
        })
    }

    fn resize_images(
        &mut self,
        from: CGRect,
        to: CGRect,
        scale: f64,
        duration: f64,
        easing: &CAMediaTimingFunction,
    ) {
        let cap = edge_width(from.size.width.min(to.size.width), scale);
        if cap < self.edge {
            self.edge = cap;
            self.source.crop_trailing(cap);
            self.wider.crop_trailing(cap);
        }
        for image in [&self.source, &self.wider] {
            image.resize(from, to, self.edge, duration, easing);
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
    motion: WidthMotion,
}

enum WidthMotion {
    Preparing {
        outbound: Option<(WidthPlan, Duration)>,
        since: Instant,
    },
    Moving {
        ends: Instant,
        turn: Option<Instant>,
    },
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
            motion: WidthMotion::Preparing {
                outbound: None,
                since: Instant::now(),
            },
        };
        if !overlay.prepare(plan, samples) {
            return None;
        }
        let outbound = first.and_then(|(first, dwell)| {
            (overlay.compatible(first) && targets_differ(first, plan))
                .then(|| first_leg_duration(dwell, plan.duration).map(|delay| (first, delay)))
                .flatten()
        });
        let initial = outbound.map_or(plan, |(first, _)| first);
        if !overlay.order(initial) {
            return None;
        }
        overlay.schedule(
            plan,
            outbound.map(|(plan, delay)| (plan.clone(), delay)),
            borders,
        );
        Some(overlay)
    }

    /// Preserve the layers already on screen, including their current animated geometry.
    pub(super) fn retarget(&mut self, plan: &WidthPlan, borders: &BorderPublisher) -> bool {
        if !self.compatible(plan) || !self.order(plan) {
            return false;
        }
        let outbound = match &self.motion {
            WidthMotion::Preparing { since, outbound } if targets_differ(&self.target, plan) => {
                outbound
                    .clone()
                    .or_else(|| {
                        first_leg_duration(since.elapsed(), plan.duration)
                            .map(|delay| (self.target.clone(), delay))
                    })
                    .filter(|(first, _)| targets_differ(first, plan))
            }
            _ => None,
        };
        self.schedule(plan, outbound, borders);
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

    fn can_draw(&self, plan: &WidthPlan) -> bool {
        plan.visible_tiles()
            .all(|tile| tile.to.size.width <= self.tiles[&tile.wsid].sample_width + 1. / plan.scale)
    }

    fn schedule(
        &mut self,
        plan: &WidthPlan,
        outbound: Option<(WidthPlan, Duration)>,
        borders: &BorderPublisher,
    ) {
        self.set_target(plan);
        self.motion = WidthMotion::Preparing {
            outbound,
            since: Instant::now(),
        };
        self.advance(borders);
        if matches!(self.motion, WidthMotion::Preparing { .. }) {
            let leg = self.staging_plan().unwrap_or(plan);
            for tile in leg.visible_tiles() {
                let available = self.tiles[&tile.wsid].sample_width;
                if tile.to.size.width > available + 1. / leg.scale {
                    tracing::debug!(
                        wsid = tile.wsid.as_u32(),
                        available,
                        requested = tile.to.size.width,
                        "Width transition waiting for wider capture"
                    );
                }
            }
            self.draw(plan, borders, Duration::ZERO, true);
        }
    }

    pub(super) fn advance(&mut self, borders: &BorderPublisher) {
        let now = Instant::now();
        match &self.motion {
            WidthMotion::Preparing { outbound, .. } => {
                let (initial, turn) = outbound
                    .as_ref()
                    .map_or((&self.target, None), |(plan, delay)| (plan, Some(now + *delay)));
                if !self.can_draw(initial) {
                    return;
                }
                let initial = initial.clone();
                let duration = self.target.duration;
                tracing::debug!(
                    display = initial.display,
                    outbound = turn.is_some(),
                    "Width transition started moving"
                );
                self.draw(&initial, borders, duration, false);
                self.motion = WidthMotion::Moving { ends: now + duration, turn };
            }
            WidthMotion::Moving { ends, turn: Some(turn) } if now >= *turn => {
                let ends = *ends;
                let latest = self.target.clone();
                if self.can_draw(&latest) {
                    self.draw(&latest, borders, ends.saturating_duration_since(now), false);
                    self.motion = WidthMotion::Moving { ends, turn: None };
                } else {
                    self.schedule(&latest, None, borders);
                }
            }
            WidthMotion::Moving { .. } => {}
        }
    }

    pub(super) fn staging_plan(&self) -> Option<&WidthPlan> {
        let WidthMotion::Preparing { outbound: Some((first, _)), .. } = &self.motion else {
            return None;
        };
        (!self.can_draw(first)
            && first.visible_tiles().any(|tile| {
                tile.to.size.width > self.tiles[&tile.wsid].sample_width + 1. / first.scale
                    && self
                        .target
                        .tiles
                        .iter()
                        .find(|t| t.wsid == tile.wsid)
                        .is_some_and(|last| last.native_to.size.width < tile.native_to.size.width)
            }))
        .then_some(first)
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

    fn draw(
        &mut self,
        plan: &WidthPlan,
        borders: &BorderPublisher,
        duration: Duration,
        hold: bool,
    ) {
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
                let to = if hold {
                    from
                } else {
                    panel_frame(tile.to, plan.screen)
                };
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
                drawing.resize_images(from, to, plan.scale, duration, &easing);
            }
        });
        CATransaction::flush();
    }

    fn set_target(&mut self, plan: &WidthPlan) {
        self.awaiting_paint = plan
            .visible_tiles()
            .filter(|tile| {
                (tile.from.size.width != tile.to.size.width
                    || tile.to.size.width > self.tiles[&tile.wsid].sample_width + 1. / plan.scale)
                    && !tile.to.intersection(&plan.screen).is_empty()
            })
            .map(|tile| tile.wsid)
            .collect();
        self.target = plan.clone();
    }

    pub(super) fn needs_endpoint(&self, wsid: WindowServerId) -> bool {
        self.awaiting_paint.contains(&wsid)
    }

    pub(super) fn update_widest(
        &mut self,
        wsid: WindowServerId,
        sample: &PreviewSurfaceFrame,
        size: CGSize,
    ) {
        if self.tiles.get(&wsid).is_some_and(|tile| size.width > tile.sample_width) {
            self.accept_sample(wsid, sample, size);
        }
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
        let size = tile.native_to.size;
        if !self.accept_sample(wsid, sample, size) {
            return false;
        }
        self.awaiting_paint.remove(&wsid);
        true
    }

    fn accept_sample(
        &mut self,
        wsid: WindowServerId,
        sample: &PreviewSurfaceFrame,
        size: CGSize,
    ) -> bool {
        let expected = self
            .staging_plan()
            .into_iter()
            .chain(std::iter::once(&self.target))
            .flat_map(|plan| &plan.tiles)
            .find(|tile| tile.wsid == wsid && tile.native_to.size == size)
            .map(|tile| tile.native_to);
        let drawing = self.tiles.get_mut(&wsid).expect("visible width transition tile");
        if sample.window_id() != wsid.as_u32() || sample.process_id() != drawing.owner.pid {
            return false;
        }
        let pixels = sample.native_pixel_size();
        let texture = if matches_native_size(pixels, size, self.target.scale) {
            Some(sample.texture_coordinates().map(f64::from))
        } else if pixels.is_none()
            && expected.is_some_and(|bounds| {
                [1., self.target.scale].into_iter().any(|scale| {
                    let output = (
                        (size.width * scale).round() as usize,
                        (size.height * scale).round() as usize,
                    );
                    sample.unpadded_snapshot_at(bounds, output)
                })
            })
        {
            Some([0., 0., 1., 1.])
        } else {
            None
        };
        let Some(texture) = texture else {
            let rejected = pixels.unwrap_or_default();
            if size.width > drawing.sample_width && drawing.rejected_width_sample != Some(rejected)
            {
                drawing.rejected_width_sample = Some(rejected);
                tracing::debug!(
                    wsid = wsid.as_u32(),
                    ?pixels,
                    width = size.width,
                    height = size.height,
                    scale = self.target.scale,
                    "Width capture has different native dimensions"
                );
            }
            return false;
        };
        if size.width > drawing.sample_width {
            with_disabled_actions(|| drawing.wider.set_sample(sample, texture, size, drawing.edge));
            drawing.sample_width = size.width;
            tracing::debug!(
                wsid = wsid.as_u32(),
                width = size.width,
                ?pixels,
                "Width transition accepted wider capture"
            );
        }
        true
    }

    pub(super) fn finished(&self) -> bool {
        let now = Instant::now();
        let ends = match &self.motion {
            WidthMotion::Preparing { since, .. } => {
                return now.duration_since(*since)
                    >= self.target.duration + Duration::from_millis(160);
            }
            WidthMotion::Moving { turn: Some(_), .. } => return false,
            WidthMotion::Moving { ends, .. } => *ends,
        };
        if now < ends {
            return false;
        }
        if now >= ends + Duration::from_millis(160) {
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

fn targets_differ(first: &WidthPlan, latest: &WidthPlan) -> bool {
    first
        .tiles
        .iter()
        .any(|old| latest.tiles.iter().any(|new| new.wid == old.wid && new.to != old.to))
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
    fn clipped_window_content_stays_at_native_scale_during_a_reversal() {
        let root = CALayer::layer();
        let mut image = TileImage::new(&root, 2.);
        let source = rect(0., 1920.);
        let edge = edge_width(960., 2.);
        let pixels = 4096.;
        let uv = [0.03125, 0., source.size.width * 2. / pixels, 1.];
        image.set_texture_geometry(uv, source.size, edge);
        let easing = CAMediaTimingFunction::functionWithControlPoints(0.2, 0.62, 0.28, 1.);
        for width in [960., 1552.5, 1221., source.size.width] {
            image.resize(source, rect(0., width), edge, 0., &easing);
            let left = image.leading.layer().frame();
            let right = image.trailing.layer().frame();
            let right_texture = image.trailing.layer().contentsRect();
            assert!(image.leading_clip.masksToBounds());
            assert_eq!(image.leading_clip.frame().max().x, right.min().x);
            assert_eq!(right.max().x, width);
            assert_eq!(left.size.width * 2., uv[2] * pixels);
            assert_eq!(right.size.width * 2., right_texture.size.width * pixels);
            assert_eq!(right_texture.max().x, uv[0] + uv[2]);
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
