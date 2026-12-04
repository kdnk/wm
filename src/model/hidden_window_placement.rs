// Modified by kdnk for wm on 2026-11-15. Original attribution is preserved in LICENSE.
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use wm_protocol::Direction;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HideCorner {
    BottomLeft,
    #[default]
    BottomRight,
}

impl HideCorner {
    pub fn opposite(self) -> Self {
        match self {
            Self::BottomLeft => Self::BottomRight,
            Self::BottomRight => Self::BottomLeft,
        }
    }
}

/// Physical scrolling constraint, prepared once from the display topology.
/// A free edge can park a window with one point still visible.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScrollingDisplayBounds {
    screen: CGRect,
    left: bool,
    right: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ScrollingTileFrame {
    pub frame: CGRect,
    pub clipped_edge: Option<Direction>,
}

impl ScrollingDisplayBounds {
    pub(crate) fn for_screen(screen: CGRect, screens: &[CGRect]) -> Option<Self> {
        let mut bounds = Self {
            screen,
            left: false,
            right: false,
        };
        for other in screens.iter().filter(|other| **other != screen) {
            if other.max().y <= screen.origin.y || other.origin.y >= screen.max().y {
                continue;
            }
            bounds.left |= other.origin.x < screen.origin.x;
            bounds.right |= other.max().x > screen.max().x;
        }
        Some(bounds)
    }

    pub(crate) fn resize_origin(self, frame: CGRect) -> Option<CGPoint> {
        (frame.origin.x < self.screen.origin.x
            || (self.right && frame.max().x > self.screen.max().x))
            .then_some(CGPoint::new(
                if self.right {
                    self.screen.origin.x
                } else {
                    self.screen.max().x - HiddenWindowPlacement::REVEAL_PX
                },
                self.apply(frame).origin.y,
            ))
    }

    pub(crate) fn for_motion(mut self, previous: CGRect) -> Self {
        let bottom = self.screen.max().y.max(previous.max().y);
        self.screen.origin.y = self.screen.origin.y.min(previous.origin.y);
        self.screen.size.height = bottom - self.screen.origin.y;
        self
    }

    fn is_parked_left(self, frame: CGRect) -> bool {
        let reveal_edge = self.screen.origin.x + HiddenWindowPlacement::REVEAL_PX;
        // Native layout may round the edge of a one-point reveal to whole points.
        frame.origin.x < self.screen.origin.x
            && frame.max().x <= reveal_edge.max(reveal_edge.round())
    }

    fn is_parked_right(self, frame: CGRect) -> bool {
        let screen_right = self.screen.max().x;
        let reveal_edge = screen_right - HiddenWindowPlacement::REVEAL_PX;
        frame.max().x > screen_right && frame.origin.x >= reveal_edge.min(reveal_edge.round())
    }

    pub(crate) fn is_parked_at_only_free_edge(self, frame: CGRect) -> bool {
        match (self.left, self.right) {
            (true, false) => self.is_parked_right(frame),
            (false, true) => self.is_parked_left(frame),
            _ => false,
        }
    }

    pub(crate) fn overscroll_clearance(
        self,
        direction: Direction,
        frames: impl Iterator<Item = CGRect>,
        scale: f64,
    ) -> f64 {
        let left = self.screen.origin.x;
        let right = self.screen.max().x;
        let edge = match direction {
            Direction::Left if self.left => (left * scale).ceil() / scale,
            Direction::Right if self.right => right,
            _ => return f64::INFINITY,
        };
        frames
            .filter_map(|frame| {
                let mut rounded = frame;
                rounded.origin.x = (frame.origin.x * scale).round() / scale;
                let placed = self.place_tile(rounded);
                (!self.is_parked_left(placed) && !self.is_parked_right(placed)).then(|| {
                    if direction == Direction::Left {
                        frame.origin.x - edge
                    } else {
                        ((edge - frame.size.width) * scale).floor() / scale - frame.origin.x
                    }
                })
            })
            .fold(f64::INFINITY, f64::min)
            .max(0.0)
    }

    pub(crate) fn place_tile(self, frame: CGRect) -> CGRect {
        if let Some(edge) = self.crossed_shared_edge(frame) {
            return self.park_clipped(frame, edge);
        }
        self.apply(frame)
    }

    pub(crate) fn place_resizable_tile(
        self,
        frame: CGRect,
        minimum_width: Option<f64>,
    ) -> ScrollingTileFrame {
        if let Some(edge) = self.crossed_shared_edge(frame)
            && let Some(minimum_width) = minimum_width
        {
            let mut visible = frame;
            if edge == Direction::Left {
                visible.origin.x = self.screen.origin.x;
                visible.size.width = frame.max().x - visible.origin.x;
            } else {
                visible.size.width = self.screen.max().x - frame.origin.x;
            }
            if visible.size.width > HiddenWindowPlacement::REVEAL_PX
                && visible.size.width >= minimum_width
            {
                return ScrollingTileFrame {
                    frame: self.apply(visible),
                    clipped_edge: Some(edge),
                };
            }
        }
        ScrollingTileFrame {
            frame: self.place_tile(frame),
            clipped_edge: None,
        }
    }

    fn crossed_shared_edge(self, frame: CGRect) -> Option<Direction> {
        let left = self.screen.origin.x;
        let right = self.screen.max().x;
        let reveal = HiddenWindowPlacement::REVEAL_PX;
        // Fitting a clipped tile against a shared edge shifts it over its neighbor.
        // Allow for rounding at both edges of a full-width tile.
        match (self.left, self.right) {
            (true, false) if frame.origin.x < left - reveal && frame.max().x < right - reveal => {
                Some(Direction::Left)
            }
            (false, true) if frame.max().x > right + reveal && frame.origin.x > left + reveal => {
                Some(Direction::Right)
            }
            _ => None,
        }
    }

    pub(crate) fn park_clipped(self, mut frame: CGRect, edge: Direction) -> CGRect {
        let reveal = HiddenWindowPlacement::REVEAL_PX;
        frame.origin.x = match edge {
            Direction::Left => self.screen.max().x - reveal,
            Direction::Right => self.screen.origin.x - frame.size.width + reveal,
            _ => unreachable!("a scrolling tile can only cross a horizontal edge"),
        };
        self.apply(frame)
    }

    pub(crate) fn apply(self, mut frame: CGRect) -> CGRect {
        let left = if self.left {
            self.screen.origin.x
        } else {
            self.screen.origin.x - frame.size.width + HiddenWindowPlacement::REVEAL_PX
        };
        let right = if self.right {
            (self.screen.max().x - frame.size.width).max(self.screen.origin.x)
        } else {
            self.screen.max().x - HiddenWindowPlacement::REVEAL_PX
        };
        frame.origin.x = match (self.left, self.right) {
            (true, false) if self.is_parked_left(frame) => right,
            (false, true) if self.is_parked_right(frame) => left,
            _ => frame.origin.x.clamp(left.min(right), right),
        };
        frame.origin.y = frame.origin.y.clamp(
            self.screen.origin.y,
            (self.screen.max().y - frame.size.height).max(self.screen.origin.y),
        );
        frame
    }

    pub(crate) fn dialog_x(self, owner: CGRect, width: f64, offset_x: f64) -> f64 {
        let reveal = HiddenWindowPlacement::REVEAL_PX;
        if !self.left && owner.max().x <= self.screen.origin.x + reveal {
            self.screen.origin.x - width + reveal
        } else if !self.right && owner.origin.x >= self.screen.max().x - reveal {
            self.screen.max().x - reveal
        } else {
            owner.origin.x + offset_x
        }
    }
}

/// Pure geometry used to place inactive-workspace windows just offscreen.
pub struct HiddenWindowPlacement;

impl HiddenWindowPlacement {
    pub(crate) const REVEAL_PX: f64 = 1.0;
    const VISIBLE_THRESHOLD_PX: f64 = 3.0;

    fn rect_for_corner(screen: CGRect, window: CGRect, corner: HideCorner) -> CGRect {
        let x = match corner {
            HideCorner::BottomLeft => screen.origin.x - window.size.width + Self::REVEAL_PX,
            HideCorner::BottomRight => screen.max().x - Self::REVEAL_PX,
        };
        CGRect::new(CGPoint::new(x, screen.max().y - Self::REVEAL_PX), window.size)
    }

    fn intersection_area(a: CGRect, b: CGRect) -> f64 {
        let width = (a.max().x.min(b.max().x) - a.origin.x.max(b.origin.x)).max(0.0);
        let height = (a.max().y.min(b.max().y) - a.origin.y.max(b.origin.y)).max(0.0);
        width * height
    }

    pub fn calculate(
        screen: CGRect,
        window: CGRect,
        preferred_corner: HideCorner,
        other_screens: &[CGRect],
    ) -> CGRect {
        let overlap = |candidate: &CGRect| {
            other_screens
                .iter()
                .filter(|other| **other != screen)
                .map(|other| Self::intersection_area(*candidate, *other))
                .sum::<f64>()
        };
        // A bottom corner lands on any display stacked below; parking just past the
        // side edge, top-aligned and no taller than the display, avoids that.
        let corners = [preferred_corner, preferred_corner.opposite()];
        let bottom = corners.map(|corner| Self::rect_for_corner(screen, window, corner));
        let side = bottom.map(|rect| {
            CGRect::new(
                CGPoint::new(rect.origin.x, screen.origin.y),
                CGSize::new(window.size.width, window.size.height.min(screen.size.height)),
            )
        });
        bottom
            .into_iter()
            .chain(side)
            // Score each candidate once; a comparator otherwise rescans all
            // displays for the current best candidate on every comparison.
            .map(|candidate| (candidate, overlap(&candidate)))
            .min_by(|(_, a), (_, b)| a.total_cmp(b))
            .map(|(candidate, _)| candidate)
            .unwrap_or(window)
    }

    pub fn is_hidden(screen: CGRect, window: CGRect, other_screens: &[CGRect]) -> bool {
        // Most parked windows expose at most a pixel. Check that inexpensive
        // case before evaluating parking candidates against every other display.
        let visible_width =
            (window.max().x.min(screen.max().x) - window.origin.x.max(screen.origin.x)).max(0.0);
        let visible_height =
            (window.max().y.min(screen.max().y) - window.origin.y.max(screen.origin.y)).max(0.0);
        visible_width <= Self::VISIBLE_THRESHOLD_PX
            || visible_height <= Self::VISIBLE_THRESHOLD_PX
            || [HideCorner::BottomLeft, HideCorner::BottomRight]
                .into_iter()
                .any(|corner| Self::calculate(screen, window, corner, other_screens) == window)
    }
}

#[cfg(test)]
mod tests {
    use objc2_core_foundation::{CGPoint, CGSize};

    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> CGRect {
        CGRect::new(CGPoint::new(x, y), CGSize::new(width, height))
    }

    #[test]
    fn scrolling_retains_its_display_across_topologies_and_rounding() {
        let screen = rect(-1200.5, -900.5, 1000.0, 800.0);
        for neighbor in [
            rect(-1200.5, -1900.5, 1500.0, 1000.0),
            rect(-1200.5, -100.5, 1500.0, 1000.0),
            rect(-2200.5, -900.5, 1000.0, 800.0),
            rect(-200.5, -900.5, 1000.0, 800.0),
            rect(-250.5, -150.5, 1000.0, 800.0),
        ] {
            let bounds = ScrollingDisplayBounds::for_screen(screen, &[neighbor]).unwrap();
            for scale in [1.0_f64, 2.0] {
                for x in [-3000.25, -1250.25, -200.25, 1000.25] {
                    let frame =
                        bounds.apply(rect((x * scale).round() / scale, -900.5, 499.5, 700.0));
                    let own = HiddenWindowPlacement::intersection_area(screen, frame);
                    assert!(own > 0.0);
                    assert!(HiddenWindowPlacement::intersection_area(neighbor, frame) <= own);
                }
            }
        }
    }

    #[test]
    fn scrolling_keeps_offscreen_tiles_parked_when_their_edge_faces_another_display() {
        let screen = rect(1000., -800., 1000., 800.);
        for (neighbor, parked_x, opposite_x, partial_x, clamped_x, dialog_x) in [
            (rect(0., -800., 1000., 800.), 601., 1999., 650., 1000., 1999.),
            (rect(2000., -800., 1000., 800.), 1999., 601., 1950., 1600., 801.),
        ] {
            let bounds = ScrollingDisplayBounds::for_screen(screen, &[screen, neighbor]).unwrap();
            let requested = rect(parked_x, -800., 400., 800.);
            let parked = bounds.apply(requested);

            assert_eq!(parked, rect(opposite_x, -800., 400., 800.));
            assert_eq!(bounds.apply(parked), parked);
            assert!(bounds.is_parked_at_only_free_edge(parked));
            assert!(!bounds.is_parked_at_only_free_edge(requested));
            assert_eq!(bounds.dialog_x(parked, 200., 100.), dialog_x);
            assert_eq!(
                bounds.apply(rect(partial_x, -800., 400., 800.)),
                rect(clamped_x, -800., 400., 800.)
            );
            let single_display = ScrollingDisplayBounds::for_screen(screen, &[screen]).unwrap();
            assert_eq!(single_display.apply(requested), requested);
        }
    }

    #[test]
    fn scrolling_recognizes_parking_rounded_outward_on_fractional_displays() {
        use crate::sys::geometry::Round;

        for (screen, neighbor, requested, opposite) in [
            (
                rect(1000.5, -800., 1000., 800.),
                rect(0.5, -800., 1000., 800.),
                rect(601.5, -800., 400., 800.),
                rect(1999.5, -800., 400., 800.),
            ),
            (
                rect(-2000.5, -800., 1000., 800.),
                rect(-1000.5, -800., 1000., 800.),
                rect(-1001.5, -800., 400., 800.),
                rect(-2399.5, -800., 400., 800.),
            ),
        ] {
            let bounds = ScrollingDisplayBounds::for_screen(screen, &[screen, neighbor]).unwrap();
            assert_eq!(bounds.apply(requested.round()), opposite);
            assert!(bounds.is_parked_at_only_free_edge(opposite.round()));
        }
    }

    #[test]
    fn shared_edge_fits_resizable_tiles_and_parks_if_the_width_cannot_fit() {
        let screen = rect(0., 0., 1000., 800.);
        for (neighbor_x, logical_x, fitted_x, parked_x, edge) in [
            (-1000., -160., 0., 999., Direction::Left),
            (1000., 560., 560., -599., Direction::Right),
        ] {
            let bounds = ScrollingDisplayBounds::for_screen(screen, &[
                screen,
                rect(neighbor_x, 0., 1000., 800.),
            ])
            .unwrap();
            let logical = rect(logical_x, 0., 600., 800.);
            let fitted = bounds.place_resizable_tile(logical, Some(400.));
            assert_eq!(fitted.clipped_edge, Some(edge));
            assert_eq!(fitted.frame, rect(fitted_x, 0., 440., 800.));

            for minimum in [None, Some(441.)] {
                let parked = bounds.place_resizable_tile(logical, minimum);
                assert_eq!(parked.clipped_edge, None);
                assert_eq!(parked.frame, rect(parked_x, 0., 600., 800.));
            }
        }
    }

    #[test]
    fn full_width_tiles_stay_visible_on_fractional_displays() {
        for (screen_x, neighbor_x, oversized_x) in
            [(1000.25, 0.25, 999.), (1000.75, 2000.75, 1001.)]
        {
            let screen = rect(screen_x, 0., 1000., 800.);
            let neighbor = rect(neighbor_x, 0., 1000., 800.);
            let bounds = ScrollingDisplayBounds::for_screen(screen, &[screen, neighbor]).unwrap();
            let rounded = rect(screen_x.round(), 0., 1000., 800.);
            assert_eq!(bounds.place_tile(rounded), screen);

            let oversized = rect(oversized_x, 0., 1001., 800.);
            assert_eq!(bounds.place_tile(oversized), rect(screen_x, 0., 1001., 800.));
        }
    }

    #[test]
    fn scrolling_motion_contracts_vertical_overflow_without_relaxing_neighbors() {
        let screen = rect(0., 0., 1000., 800.);
        let bounds =
            ScrollingDisplayBounds::for_screen(screen, &[screen, rect(1000., 0., 1000., 800.)])
                .unwrap();
        for direction in [-1., 1.] {
            let mut previous = rect(700., direction * 30., 400., 800.);
            for expected in [30., 20., 10., 0.] {
                let requested = rect(700., direction * expected, 400., 800.);
                let motion = bounds.for_motion(previous);
                let frame = motion.apply(requested);
                assert_eq!(frame.origin.y, direction * expected);
                assert_eq!(frame.origin.x, 600.);
                let more_overflow = motion.apply(rect(700., direction * 100., 400., 800.));
                assert_eq!(more_overflow.origin.y, previous.origin.y);
                previous = frame;
            }
            assert_eq!(
                bounds.apply(rect(100., direction * 30., 400., 800.)).origin.y,
                0.
            );
        }
        let inside = rect(100., 0., 400., 800.);
        assert_eq!(
            bounds.for_motion(inside).apply(rect(100., 30., 400., 800.)),
            inside
        );
    }

    #[test]
    fn anchors_to_requested_corner() {
        let hidden = HiddenWindowPlacement::calculate(
            rect(0.0, 0.0, 1000.0, 800.0),
            rect(10.0, 20.0, 200.0, 100.0),
            HideCorner::BottomRight,
            &[],
        );
        assert_eq!(hidden, rect(999.0, 799.0, 200.0, 100.0));
    }

    #[test]
    fn avoids_an_adjacent_monitor() {
        let screen = rect(0.0, 0.0, 1000.0, 800.0);
        let hidden = HiddenWindowPlacement::calculate(
            screen,
            rect(0.0, 0.0, 200.0, 100.0),
            HideCorner::BottomRight,
            &[rect(1000.0, 0.0, 1000.0, 800.0)],
        );
        assert_eq!(hidden.origin.x, -199.0);
    }

    #[test]
    fn parks_beside_the_display_when_another_display_sits_below() {
        let upper = rect(81.0, -1049.0, 1920.0, 1049.0);
        let lower = rect(0.0, 40.0, 2056.0, 1289.0);
        let window = rect(16.0, 100.0, 1007.0, 1219.0);
        let hidden =
            HiddenWindowPlacement::calculate(upper, window, HideCorner::BottomRight, &[lower]);
        assert_eq!(hidden, rect(2000.0, -1049.0, 1007.0, 1049.0));
        assert!(HiddenWindowPlacement::is_hidden(upper, hidden, &[lower]));
    }
}
