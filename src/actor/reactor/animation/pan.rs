// Modified by kdnk for wm on 2026-12-06. Original attribution is preserved in LICENSE.
use objc2_core_foundation::CGRect;

use crate::actor::app::WindowId;
use crate::model::hidden_window_placement::HiddenWindowPlacement;

const MAX_EXTRA_GAP: f64 = 48.;

#[derive(Clone, Copy)]
pub(super) struct Tile {
    pub wid: WindowId,
    pub strip: CGRect,
    pub observed: CGRect,
    pub published: CGRect,
    pub target: CGRect,
}

impl Tile {
    pub fn reached(self, frame: CGRect) -> bool {
        (self.observed.origin.x - frame.origin.x).abs() <= 0.5
    }

    pub fn next_x(self, tiles: &[Self], screen: CGRect, scale: f64) -> f64 {
        if !self.reached(self.published) {
            return self.published.origin.x;
        }
        let start = self.observed.origin.x;
        let target = self.target.origin.x;
        let reveal = HiddenWindowPlacement::REVEAL_PX;
        let occupied = |frame: &CGRect| {
            frame.max().x > screen.min().x + reveal && frame.min().x < screen.max().x - reveal
        };
        let neighbors = tiles.iter().filter(|other| {
            other.wid != self.wid
                && other.strip.min().y < self.strip.max().y
                && other.strip.max().y > self.strip.min().y
        });
        let on_screen = |tile: &&Tile| occupied(&tile.observed) || occupied(&tile.target);
        let left = |tile: &&Tile| tile.strip.max().x <= self.strip.min().x;
        let right = |tile: &&Tile| tile.strip.min().x >= self.strip.max().x;

        if target > start {
            let limit = neighbors
                .clone()
                .filter(right)
                .flat_map(|tile| [tile.observed, tile.published])
                .filter(occupied)
                .map(|frame| frame.min().x - self.observed.size.width)
                .fold(target, f64::min);
            let limit = neighbors
                .filter(left)
                .filter(on_screen)
                .map(|tile| {
                    let gap = self.strip.min().x - tile.strip.max().x;
                    tile.observed.max().x.min(tile.published.max().x) + gap + MAX_EXTRA_GAP
                })
                .fold(limit, f64::min);
            ((limit * scale).floor() / scale).max(start)
        } else if target < start {
            let limit = neighbors
                .clone()
                .filter(left)
                .flat_map(|tile| [tile.observed, tile.published])
                .filter(occupied)
                .map(|frame| frame.max().x)
                .fold(target, f64::max);
            let limit = neighbors
                .filter(right)
                .filter(on_screen)
                .map(|tile| {
                    let gap = tile.strip.min().x - self.strip.max().x;
                    tile.observed.min().x.max(tile.published.min().x)
                        - self.observed.size.width
                        - gap
                        - MAX_EXTRA_GAP
                })
                .fold(limit, f64::max);
            ((limit * scale).ceil() / scale).min(start)
        } else {
            target
        }
    }
}

#[cfg(test)]
mod tests {
    use objc2_core_foundation::{CGPoint, CGSize};

    use super::*;

    #[test]
    fn a_neighbor_can_fill_a_gap_on_a_backing_pixel() {
        let rect = |x, width| CGRect::new(CGPoint::new(x, 0.), CGSize::new(width, 100.));
        let left = Tile {
            wid: WindowId::new(1, 1),
            strip: rect(0., 100.),
            observed: rect(0.5, 100.),
            published: rect(0.5, 100.),
            target: rect(0.5, 100.),
        };
        let right = Tile {
            wid: WindowId::new(2, 1),
            strip: rect(100., 100.),
            observed: rect(101., 100.),
            published: rect(101., 100.),
            target: rect(100.5, 100.),
        };
        assert_eq!(right.next_x(&[left, right], rect(0., 300.), 2.), 100.5);
    }

    #[test]
    fn adjacent_apps_clear_space_before_a_neighbor_enters_it() {
        let rect = |x, width| CGRect::new(CGPoint::new(x, 0.), CGSize::new(width, 100.));
        let screen = rect(-500., 1200.);
        let mut tiles = [0, 1, 2].map(|index| {
            let frame = rect(index as f64 * 100., 100.);
            Tile {
                wid: WindowId::new(index + 1, 1),
                strip: frame,
                observed: frame,
                published: frame,
                target: frame,
            }
        });
        let mut in_flight = [None; 3];
        let mut motion = 0;
        for tick in 0..42 {
            let offset = match tick {
                0..=3 => -60.,
                4..=7 => 130.,
                8..=11 => -100.,
                _ => 45.,
            };
            for (tile, pending) in tiles.iter_mut().zip(&mut in_flight) {
                tile.target.origin.x = tile.strip.origin.x + offset;
                if pending.is_some_and(|ready| ready == tick) {
                    tile.observed = tile.published;
                    *pending = None;
                    motion += 1;
                }
            }
            assert!(tiles.windows(2).all(|w| w[0].observed.max().x <= w[1].observed.min().x));
            assert!(
                tiles
                    .windows(2)
                    .all(|w| { w[1].observed.min().x - w[0].observed.max().x <= MAX_EXTRA_GAP })
            );

            let allowed = tiles.map(|tile| tile.next_x(&tiles, screen, 2.));
            for (index, (tile, next)) in tiles.iter_mut().zip(allowed).enumerate() {
                if tile.published.origin.x != next {
                    assert!(in_flight[index].is_none());
                    tile.published.origin.x = next;
                    in_flight[index] = Some(tick + index + 1);
                }
            }
        }
        assert!(motion > tiles.len());
        assert!(tiles.iter().all(|tile| tile.observed == tile.target));
    }
}
