// Modified by kdnk for wm on 2026-11-19. Original attribution is preserved in LICENSE.
use cgs::compositor::{
    CgsWindow, CgsWindowError, WindowSurface, WindowTransaction, with_disabled_actions,
};
use objc2::rc::Retained;
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGColor, CGColorSpace, kCGColorSpaceSRGB};
use objc2_quartz_core::CALayer;

use crate::common::collections::hash_map::Entry;
use crate::common::collections::{HashMap, HashSet};
use crate::common::config::WindowBorderSettings;
use crate::sys::geometry::CGRectExt;
use crate::sys::screen::SpaceId;
use crate::sys::skylight::SLSWindowTags;
use crate::sys::window_server::{self, OnScreenWindow, WindowIterator, WindowServerId};

pub struct BorderTarget {
    pub window: WindowServerId,
    pub frame: CGRect,
    pub width_clip: Option<CGRect>,
    pub dialog_parent: Option<WindowServerId>,
    pub visible: bool,
}

#[derive(Default)]
pub struct WindowBorders {
    borders: HashMap<WindowServerId, Border>,
}

impl WindowBorders {
    pub fn sync(
        &mut self,
        targets: &[BorderTarget],
        focused: Option<WindowServerId>,
        settings: &WindowBorderSettings,
        reorder: bool,
    ) {
        if !settings.enabled {
            self.borders.clear();
            return;
        }

        let stack = if targets.iter().any(|target| target.visible && target.dialog_parent.is_some())
        {
            window_server::on_screen_windows_front_to_back()
        } else {
            Vec::new()
        };
        let mut retained = HashSet::default();
        let mut parked_tile = None;
        for &BorderTarget {
            window: target,
            frame,
            width_clip,
            dialog_parent,
            visible,
        } in targets
        {
            if !visible {
                let Some(border) = self.borders.get_mut(&target) else {
                    continue;
                };
                let just_parked = border.shown;
                if border.hide().is_ok() {
                    if dialog_parent.is_some() {
                        retained.insert(target);
                    } else if just_parked || parked_tile.is_none() {
                        parked_tile = Some(target);
                    }
                }
                continue;
            }
            let is_focused = focused == Some(target);
            let color = if is_focused {
                settings.active_color
            } else {
                settings.inactive_color
            };
            if color >> 24 == 0 || frame.size.width <= 0.0 || frame.size.height <= 0.0 {
                continue;
            }
            let mut style = BorderStyle::new(frame, width_clip, settings.width, color);
            style.raised = dialog_parent.is_some_and(|parent| {
                self.can_raise_dialog_border(&stack, target, parent, frame, style.frame)
            });
            let result = match self.borders.entry(target) {
                Entry::Vacant(entry) => Border::new(target, style).map(|border| {
                    entry.insert(border);
                }),
                Entry::Occupied(mut entry) => entry.get_mut().update(target, style, reorder),
            };
            if let Err(error) = result {
                tracing::debug!(?target, %error, "could not display window border");
            } else {
                retained.insert(target);
            }
        }
        self.borders
            .retain(|target, _| Some(*target) == parked_tile || retained.contains(target));
    }

    fn can_raise_dialog_border(
        &self,
        stack: &[OnScreenWindow],
        target: WindowServerId,
        parent: WindowServerId,
        inner: CGRect,
        outer: CGRect,
    ) -> bool {
        let Some(index) = stack.iter().position(|window| window.id == target) else {
            return false;
        };
        let layer = stack[index].layer;
        !stack[..index].iter().any(|window| {
            window.id != parent
                && window.layer == layer
                && window.frame.intersection(&outer).area()
                    > window.frame.intersection(&inner).area()
                && !self.borders.values().any(|border| border.window.id() == window.id.0)
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
struct BorderStyle {
    frame: CGRect,
    width_clip: Option<CGRect>,
    width: f64,
    color: u32,
    raised: bool,
}

impl BorderStyle {
    fn outer(frame: CGRect, width: f64) -> CGRect {
        CGRect::new(
            CGPoint::new(frame.origin.x - width, frame.origin.y - width),
            CGSize::new(frame.size.width + width * 2., frame.size.height + width * 2.),
        )
    }

    fn new(frame: CGRect, width_clip: Option<CGRect>, width: f64, color: u32) -> Self {
        Self {
            frame: Self::outer(frame, width),
            width_clip,
            width,
            color,
            raised: false,
        }
    }

    fn stroke_in(self, surface: CGRect) -> CGRect {
        CGRect::new(
            CGPoint::new(self.frame.origin.x - surface.origin.x, 0.),
            self.frame.size,
        )
    }

    fn surface_frame(self, previous: Option<(Self, CGRect)>) -> CGRect {
        let wanted = self.width_clip.map_or(self.frame, |crop| Self::outer(crop, self.width));
        if let Some((old_style, surface)) = previous
            && (self.width_clip.is_some()
                || old_style.width_clip.is_some()
                || old_style.frame == self.frame)
            && surface.origin.y == wanted.origin.y
            && surface.size.height == wanted.size.height
            && surface.contains_rect(wanted)
        {
            return surface;
        }
        wanted
    }

    fn mask_bounds(self, inner_radius: f64) -> Option<CGRect> {
        let clip = self.width_clip?;
        let left = if clip.origin.x > self.frame.origin.x + self.width + 1. {
            clip.origin.x - self.frame.origin.x + inner_radius
        } else {
            0.
        };
        let right = if clip.max().x < self.frame.max().x - self.width - 1. {
            clip.max().x - self.frame.origin.x - inner_radius
        } else {
            self.frame.size.width
        };
        Some(CGRect::new(
            CGPoint::new(left, 0.),
            CGSize::new((right - left).max(0.), self.frame.size.height),
        ))
    }

    fn paint(self, layer: &CALayer, inner_radius: f64) {
        let [alpha, red, green, blue] =
            self.color.to_be_bytes().map(|value| f64::from(value) / 255.0);
        let color = CGColor::new_srgb(red, green, blue, alpha);
        layer.setBorderColor(Some(&color));
        layer.setBorderWidth(self.width);
        layer.setCornerRadius(inner_radius + self.width);
        if let Some(bounds) = self.mask_bounds(inner_radius) {
            let mask = layer.mask().unwrap_or_else(CALayer::layer);
            mask.setFrame(bounds);
            mask.setBackgroundColor(Some(&CGColor::new_srgb(0., 0., 0., 1.)));
            unsafe { layer.setMask(Some(&mask)) };
        } else {
            unsafe { layer.setMask(None) };
        }
    }
}

struct Border {
    // WindowSurface detaches from its window during drop.
    surface: WindowSurface,
    window: CgsWindow,
    root: Retained<CALayer>,
    layer: Retained<CALayer>,
    surface_frame: CGRect,
    style: BorderStyle,
    inner_radius: f64,
    space: Option<SpaceId>,
    level: Option<(i32, i32)>,
    shown: bool,
}

impl Border {
    fn new(target: WindowServerId, style: BorderStyle) -> Result<Self, CgsWindowError> {
        let surface_frame = style.surface_frame(None);
        let bounds = CGRect::new(CGPoint::ZERO, surface_frame.size);
        // Managed CGS windows can interleave with application windows at the same level.
        let window = CgsWindow::new(bounds)?;
        window.set_resolution(2.0)?;
        window.set_opacity(false)?;
        window.clear_backing(bounds.size)?;
        let tx = WindowTransaction::new()?;
        tx.set_rounded_frame(&window, surface_frame, 0.0)?;
        tx.commit();
        window.disable_shadow();
        let inner_radius = WindowIterator::new(&[target])
            .and_then(|query| query.advance()?.corner_radius())
            .unwrap_or(9.0);
        let root = CALayer::layer();
        let layer = CALayer::layer();
        with_disabled_actions(|| {
            root.setAnchorPoint(CGPoint::ZERO);
            root.setPosition(CGPoint::ZERO);
            root.setBounds(bounds);
            root.setContentsScale(2.0);
            root.addSublayer(&layer);
            layer.setAnchorPoint(CGPoint::ZERO);
            layer.setFrame(style.stroke_in(surface_frame));
            layer.setContentsScale(2.0);
            layer.setOpaque(false);
            style.paint(&layer, inner_radius);
        });
        let surface = WindowSurface::new(window.id(), bounds, &root)?;
        if let Some(srgb) = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB })) {
            surface.set_color_space(&srgb)?;
        }
        surface.flush();
        let mut border = Self {
            surface,
            window,
            root,
            layer,
            surface_frame,
            style,
            inner_radius,
            space: None,
            level: None,
            shown: true,
        };
        border.order_above(target)?;
        Ok(border)
    }

    fn order_above(&mut self, target: WindowServerId) -> Result<(), CgsWindowError> {
        let sticky = SLSWindowTags::ON_ALL_WORKSPACES.bits();
        if window_server::window_tags(target).is_some_and(|tags| tags & sticky != 0) {
            self.window.set_tags(sticky)?;
            self.space = None;
        } else {
            self.window.clear_tags(sticky)?;
            if let Some(space) = window_server::window_space(target)
                && self.space != Some(space)
            {
                window_server::move_window_to_space(WindowServerId(self.window.id()), space)
                    .map_err(CgsWindowError::Property)?;
                self.space = Some(space);
            }
        }
        if let Some(level) = window_server::window_level(target.as_u32()) {
            let level = level as i32;
            // Keep the outline above an editor that WindowServer can reorder with its dialog.
            let sublevel = window_server::window_sub_level(target.as_u32())
                .saturating_add(i32::from(self.style.raised));
            if self.level != Some((level, sublevel)) {
                if self.level.map(|(previous, _)| previous) != Some(level) {
                    self.window.set_level(level)?;
                }
                self.window.set_sublevel(sublevel)?;
                self.level = Some((level, sublevel));
            }
        }
        self.window.order_above(Some(target.as_u32()))
    }

    fn hide(&mut self) -> Result<(), CgsWindowError> {
        if self.shown {
            self.window.set_alpha(0.0)?;
            self.shown = false;
        }
        Ok(())
    }

    fn update(
        &mut self,
        target: WindowServerId,
        style: BorderStyle,
        reorder: bool,
    ) -> Result<(), CgsWindowError> {
        let revealing = !self.shown;
        let surface_frame = style.surface_frame(Some((self.style, self.surface_frame)));
        let resized = surface_frame.size != self.surface_frame.size;
        let repaint = style.color != self.style.color
            || style.width != self.style.width
            || style.mask_bounds(self.inner_radius) != self.style.mask_bounds(self.inner_radius);
        let bounds = CGRect::new(CGPoint::ZERO, surface_frame.size);
        let tx = if revealing || surface_frame != self.surface_frame {
            let tx = WindowTransaction::new()?;
            if resized {
                tx.set_rounded_frame(&self.window, surface_frame, 0.0)?;
                self.surface.set_bounds_in(&tx, bounds);
            } else {
                tx.move_window(&self.window, surface_frame.origin);
            }
            if revealing {
                tx.set_alpha(&self.window, 1.0);
            }
            Some(tx)
        } else {
            None
        };
        let stroke = style.stroke_in(surface_frame);
        let stroke_changed = stroke != self.style.stroke_in(self.surface_frame);
        if resized || stroke_changed || repaint {
            with_disabled_actions(|| {
                if resized {
                    self.root.setBounds(bounds);
                }
                if stroke_changed {
                    self.layer.setFrame(stroke);
                }
                if repaint {
                    style.paint(&self.layer, self.inner_radius);
                }
            });
            self.surface.flush();
        }
        if let Some(tx) = tx {
            tx.commit();
            self.shown = true;
        }
        let raised_changed = self.style.raised != style.raised;
        self.style = style;
        self.surface_frame = surface_frame;
        if reorder || raised_changed || revealing {
            self.order_above(target)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn width_clip_preserves_vertical_extent_and_the_stationary_side() {
        let wide = CGRect::new(CGPoint::new(100., 40.), CGSize::new(900., 700.));
        let clip_at = |x| CGRect::new(CGPoint::new(x, 40.), CGSize::new(450., 700.));
        let mask = |clip| BorderStyle::new(wide, clip, 4., 0).mask_bounds(9.);
        let left = mask(Some(clip_at(100.))).unwrap();
        let right = mask(Some(clip_at(550.))).unwrap();
        assert_eq!(left, CGRect::new(CGPoint::ZERO, CGSize::new(445., 708.)));
        assert_eq!(
            right,
            CGRect::new(CGPoint::new(463., 0.), CGSize::new(445., 708.))
        );
        assert_eq!(mask(None), None);
    }
}
