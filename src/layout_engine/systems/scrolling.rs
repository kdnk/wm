// Modified by kdnk for wm on 2026-11-14. Original attribution is preserved in LICENSE.
//! A strip of persistent columns in world coordinates, translated by one camera.
//! View targets follow niri's fit/center and gesture snap semantics. Ordinary layout
//! animation remains in the reactor; touchpad release belongs to the camera.
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::actor::app::{WindowId, pid_t};
use crate::common::collections::{HashMap, HashSet};
use crate::common::config::{
    GapSettings, ScrollingAlignment, ScrollingLayoutSettings, WindowInsertionPoint,
};
use crate::layout_engine::systems::constraints::{AxisConstraints, solve_axis_lengths};
use crate::layout_engine::systems::{
    LayoutSystem, WindowLayoutConstraints, reconcile_app_membership,
};
use crate::layout_engine::utils::compute_tiling_area;
use crate::layout_engine::{
    ColumnId, ColumnPlacement, Direction, HorizontalResizeAnchor, LayoutId, ResizeOrientation,
    WindowDropAction,
};
use crate::model::hidden_window_placement::{HiddenWindowPlacement, ScrollingDisplayBounds};
use crate::sys::geometry::Round;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq)]
enum ColumnWidth {
    #[default]
    Default,
    Proportion(f64),
    Fixed(f64),
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Column {
    id: ColumnId,
    windows: Vec<WindowId>,
    active_window: usize,
    width: ColumnWidth,
    height_weights: Vec<f64>,
}

impl Column {
    fn preserved_width(
        &self,
        constraints: &HashMap<WindowId, WindowLayoutConstraints>,
        inactive: &HashSet<WindowId>,
    ) -> Option<f64> {
        match self.width {
            ColumnWidth::Fixed(width) => Some(width),
            ColumnWidth::Default => self
                .windows
                .iter()
                .find(|wid| !inactive.contains(*wid))
                .and_then(|wid| constraints.get(wid))
                .map(|c| c.locked_width)
                .filter(|w| w.is_finite() && *w > 0.0),
            ColumnWidth::Proportion(_) => None,
        }
    }

    fn resolved_width(
        &self,
        view: f64,
        gap: f64,
        settings: &ScrollingLayoutSettings,
        constraints: &HashMap<WindowId, WindowLayoutConstraints>,
        inactive: &HashSet<WindowId>,
    ) -> f64 {
        let ratio = match self.width {
            ColumnWidth::Fixed(width) => width_ratio(view, gap, width),
            ColumnWidth::Proportion(ratio) => ratio,
            ColumnWidth::Default if settings.preserve_window_sizes => self
                .preserved_width(constraints, inactive)
                .map_or(settings.column_width_ratio, |w| width_ratio(view, gap, w)),
            ColumnWidth::Default => settings.column_width_ratio,
        };
        proportional_width(view, gap, clamp_ratio(ratio, settings))
    }

    fn selected(&self) -> Option<WindowId> { self.windows.get(self.active_window).copied() }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct ViewBookmark {
    column: ColumnId,
    // Relative to the bookmarked column so edits to preceding columns reconcile naturally.
    relative_offset: f64,
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(from = "f64")]
enum Viewport {
    #[default]
    Uninitialized,
    Static(f64),
    // Keep the previous position until the presenter starts the new target.
    Pending {
        from: f64,
        target: f64,
    },
    Gesture(f64),
    Animation(CameraSpring),
}

impl Viewport {
    // Layout queries use the requested offset; the presenter also needs the
    // previous offset until it starts the animation.
    fn offset(&self) -> f64 {
        match self {
            Self::Uninitialized => 0.0,
            Self::Static(offset) | Self::Gesture(offset) => *offset,
            Self::Pending { target, .. } => *target,
            Self::Animation(spring) => spring.current,
        }
    }

    fn start_offset(&self) -> f64 {
        match self {
            Self::Pending { from, .. } => *from,
            _ => self.offset(),
        }
    }

    fn target_offset(&self) -> f64 {
        match self {
            Self::Animation(spring) => spring.target,
            _ => self.offset(),
        }
    }

    fn set_target(&mut self, target: f64) {
        let from = self.start_offset();
        *self = if from == target {
            Self::Static(target)
        } else {
            Self::Pending { from, target }
        };
    }

    fn sample(&mut self, now: Instant, scale: f64) -> Option<bool> {
        if let Self::Pending { target, .. } = *self {
            *self = Self::Static(target);
            return Some(false);
        }
        let Self::Animation(spring) = self else {
            return None;
        };
        // Bounds constrain the destination. After a column closes, the previous
        // position can lie outside them and must remain visible while returning.
        if spring.sample(now, scale) {
            *self = Self::Static(spring.target);
            Some(false)
        } else {
            Some(true)
        }
    }

    fn rebase(&mut self, delta: f64) {
        match self {
            Self::Uninitialized => {}
            Self::Static(offset) | Self::Gesture(offset) => *offset += delta,
            Self::Pending { from, target } => {
                *from += delta;
                *target += delta;
            }
            Self::Animation(spring) => {
                spring.from += delta;
                spring.target += delta;
                spring.current += delta;
            }
        }
    }
}

/// Niri's default horizontal-view-movement: mass 1, critical damping, stiffness 800.
#[derive(Clone, Debug)]
pub(crate) struct CameraSpring {
    from: f64,
    target: f64,
    velocity: f64,
    current: f64,
    current_velocity: f64,
    started: Instant,
    sampled: Instant,
    omega: f64,
}
impl CameraSpring {
    pub(crate) fn new(from: f64, target: f64, velocity: f64, started: Instant) -> Self {
        Self {
            from,
            target,
            velocity,
            current: from,
            current_velocity: velocity,
            started,
            sampled: started,
            omega: 800.0_f64.sqrt(),
        }
    }

    fn with_duration(
        from: f64,
        target: f64,
        velocity: f64,
        started: Instant,
        duration: Duration,
    ) -> Self {
        Self {
            omega: if duration.is_zero() {
                f64::INFINITY
            } else {
                12.0 / duration.as_secs_f64()
            },
            ..Self::new(from, target, velocity, started)
        }
    }

    pub(crate) fn position_velocity(&self, now: Instant) -> (f64, f64) {
        let t = now.saturating_duration_since(self.started).as_secs_f64();
        let omega = self.omega;
        if !omega.is_finite() {
            return (self.target, 0.0);
        }
        let x0 = self.from - self.target;
        let b = omega * x0 + self.velocity;
        let envelope = (-omega * t).exp();
        (
            self.target + envelope * (x0 + b * t),
            envelope * (self.velocity - omega * b * t),
        )
    }

    pub(crate) fn sample(&mut self, now: Instant, scale: f64) -> bool {
        let now = now.max(self.sampled);
        let (position, velocity) = self.position_velocity(now);
        self.current = position;
        self.current_velocity = velocity;
        self.sampled = now;
        // Check both position and speed so crossing the target cannot finish early.
        (self.current - self.target).abs() <= 0.25 / scale
            && velocity.abs() / self.omega <= 0.25 / scale
    }
}

impl From<f64> for Viewport {
    fn from(offset: f64) -> Self { Self::Static(if offset.is_finite() { offset } else { 0.0 }) }
}

/// Semantic release result; animation, when enabled, belongs to the viewport.
#[derive(Clone, Copy, Debug)]
pub struct ViewportRelease {
    pub window: WindowId,
    pub offset: f64,
    pub from_offset: f64,
    pub velocity: f64,
}

#[derive(Clone, Copy, Debug)]
struct ColumnGeometry {
    id: ColumnId,
    world_x: f64,
    width: f64,
}

#[derive(Clone, Copy, Debug)]
struct SnapPoint {
    offset: f64,
    column: usize,
}

#[derive(Clone, Debug)]
struct Geometry {
    screen: CGRect,
    tiling: CGRect,
    gaps: GapSettings,
    constraints: HashMap<WindowId, WindowLayoutConstraints>,
    columns: Vec<ColumnGeometry>,
    frames: Arc<[(WindowId, CGRect)]>,
    bounds: (f64, f64),
    snaps: Vec<SnapPoint>,
}

/// Prepared world frames and temporary camera motion. Built only at semantic
/// boundaries; sampling does not enter the layout engine.
#[derive(Debug)]
pub(crate) struct ViewportPresentation {
    viewport: Viewport,
    motion: Arc<Mutex<MotionHistory>>,
    bounds: (f64, f64),
    gesture_bounds: Option<(f64, f64)>,
    width: f64,
    tiling: CGRect,
    screen: CGRect,
    rebase: f64,
    world: Option<StripGeometry>,
    previous_world: Option<StripGeometry>,
}

#[derive(Clone, Debug)]
struct StripGeometry {
    frames: Arc<[(WindowId, CGRect)]>,
    origin: f64,
    viewport: f64,
}

/// Rendered scalar state, read only at semantic boundaries. Motion samples stay
/// shared so release keeps the exact touchpad velocity history without cloning
/// a camera or copying history on each display refresh.
#[derive(Clone, Debug)]
pub(crate) struct PresentedViewport {
    pub offset: f64,
    pub rendered_offset: f64,
    pub velocity: f64,
    pub target: f64,
    pub gesturing: bool,
    pub timestamp: Instant,
    motion: Arc<Mutex<MotionHistory>>,
    omega: Option<f64>,
    world: Option<StripGeometry>,
}

impl ViewportPresentation {
    pub(crate) fn rebase_since(&self, old: &Self) -> f64 { self.rebase - old.rebase }

    pub(crate) fn strip_frame(&self, mut world: CGRect) -> CGRect {
        world.origin.x += self.tiling.origin.x - self.rebase;
        world
    }

    pub(crate) fn previous_strip_frame(&self, wid: WindowId, target: CGRect) -> Option<CGRect> {
        let world = self.previous_world.as_ref()?;
        let mut frame = if self
            .world
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(&current.frames, &world.frames))
        {
            target
        } else {
            world.frames.iter().find(|(w, _)| *w == wid)?.1.round()
        };
        frame.origin.x += world.origin;
        Some(frame)
    }

    pub(crate) fn previous_offset(&self) -> Option<f64> {
        self.previous_world.as_ref().map(|old| old.viewport + self.rebase)
    }

    pub fn offset(&self) -> f64 { self.viewport.start_offset() }

    pub fn rendered_offset(&self) -> f64 {
        let offset = self.offset();
        if self.gesturing() {
            // Workspace handoff still measures raw overflow, independently of this resistance.
            self.motion.lock().rendered_offset(offset, self.width)
        } else {
            offset
        }
    }

    pub fn gesturing(&self) -> bool { matches!(self.viewport, Viewport::Gesture(_)) }

    pub fn animated(&self) -> bool { matches!(self.viewport, Viewport::Animation(_)) }

    pub fn finish(&mut self) {
        if !self.gesturing() {
            self.viewport = Viewport::Static(self.target());
        }
    }

    pub fn target(&self) -> f64 {
        match &self.viewport {
            Viewport::Animation(s) => s.target,
            Viewport::Pending { target, .. } => *target,
            _ => self.offset(),
        }
    }

    pub fn retarget(&mut self, from: f64, velocity: f64, now: Instant, duration: Duration) {
        let target = self.target();
        self.viewport = Viewport::Animation(CameraSpring::with_duration(
            from, target, velocity, now, duration,
        ));
    }

    pub fn position_velocity(&self, now: Instant) -> (f64, f64) {
        match &self.viewport {
            Viewport::Animation(s) => s.position_velocity(s.sampled.max(now)),
            Viewport::Gesture(_) => (self.rendered_offset(), self.motion.lock().visual_velocity()),
            _ => (self.offset(), 0.0),
        }
    }

    pub fn prepare_gesture_bounds(
        &mut self,
        bounds: ScrollingDisplayBounds,
        frames: impl Iterator<Item = CGRect> + Clone,
        scale: f64,
    ) {
        let clearance = |direction, offset| {
            bounds.overscroll_clearance(
                direction,
                frames
                    .clone()
                    .map(|frame| translate_frame(frame, offset, self.tiling, self.screen, true)),
                scale,
            )
        };
        let (lower, upper) = self.bounds;
        self.gesture_bounds = Some((
            lower - clearance(Direction::Right, lower),
            upper + clearance(Direction::Left, upper),
        ));
    }

    pub fn constrain_native_motion(&self, offset: f64, velocity: f64) -> (f64, f64) {
        if let Some((lower, upper)) = self.gesture_bounds {
            let bounded = offset.clamp(lower, upper);
            if bounded != offset
                || (offset == lower && velocity < 0.0)
                || (offset == upper && velocity > 0.0)
            {
                return (bounded, 0.0);
            }
        }
        (offset, velocity)
    }

    pub fn update(&mut self, delta: f64, time: Duration) {
        if let Viewport::Gesture(offset) = &mut self.viewport {
            self.motion
                .lock()
                .update(offset, self.bounds, self.width, delta * self.width, time);
        }
    }

    pub fn sample(&mut self, now: Instant, scale: f64) -> bool {
        self.viewport.sample(now, scale).unwrap_or(self.gesturing())
    }

    pub fn snapshot(&self, now: Instant) -> PresentedViewport {
        let velocity = match &self.viewport {
            Viewport::Animation(s) => s.current_velocity,
            _ => 0.0,
        };
        let (rendered_offset, velocity) =
            self.constrain_native_motion(self.rendered_offset(), velocity);
        PresentedViewport {
            offset: self.offset(),
            rendered_offset,
            velocity,
            target: self.target(),
            gesturing: self.gesturing(),
            timestamp: now,
            motion: self.motion.clone(),
            world: self.world.clone().map(|mut world| {
                world.viewport = rendered_offset - self.rebase;
                world
            }),
            omega: match &self.viewport {
                Viewport::Animation(s) => Some(s.omega),
                _ => None,
            },
        }
    }

    pub fn target_frame(&self, frame: CGRect, fixed: bool, scale: f64) -> CGRect {
        self.frame_at_offset(frame, fixed, scale, self.target())
    }

    pub fn frame_at_offset(&self, frame: CGRect, fixed: bool, scale: f64, offset: f64) -> CGRect {
        let frame = if fixed {
            frame
        } else {
            translate_frame(frame, offset, self.tiling, self.screen, true)
        };
        Self::round_origin(frame, scale)
    }

    pub(crate) fn logical_frame_at_offset(&self, frame: CGRect, scale: f64, offset: f64) -> CGRect {
        Self::round_origin(
            translate_frame(frame, offset, self.tiling, self.screen, false),
            scale,
        )
    }

    pub(crate) fn logical_layout_frame(&self, frame: CGRect) -> CGRect {
        self.logical_frame_at_offset(frame, 1., self.viewport.offset())
    }

    pub(crate) fn park_frame(&self, frame: CGRect) -> CGRect {
        park_frame(frame, self.tiling, self.screen)
    }

    fn round_origin(mut frame: CGRect, scale: f64) -> CGRect {
        frame.origin.x = (frame.origin.x * scale).round() / scale;
        frame.origin.y = (frame.origin.y * scale).round() / scale;
        frame
    }
}

fn translate_frame(
    mut frame: CGRect,
    offset: f64,
    tiling: CGRect,
    screen: CGRect,
    park: bool,
) -> CGRect {
    frame.origin.x += tiling.origin.x - offset;
    if park {
        frame = park_frame(frame, tiling, screen);
    }
    frame
}

fn park_frame(mut frame: CGRect, tiling: CGRect, screen: CGRect) -> CGRect {
    if frame.max().x <= tiling.origin.x {
        frame.origin.x = screen.origin.x - frame.size.width + HiddenWindowPlacement::REVEAL_PX;
    } else if frame.origin.x >= tiling.max().x {
        frame.origin.x = screen.max().x - HiddenWindowPlacement::REVEAL_PX;
    }
    frame
}

fn proportional_width(view: f64, gap: f64, ratio: f64) -> f64 {
    ((view + gap) * ratio - gap).max(1.0)
}

fn width_ratio(view: f64, gap: f64, width: f64) -> f64 { (width + gap) / (view + gap).max(1.0) }

fn clamp_ratio(ratio: f64, settings: &ScrollingLayoutSettings) -> f64 {
    let min = settings.min_column_width_ratio.max(0.05);
    let max = settings.max_column_width_ratio.max(min);
    if ratio.is_finite() {
        ratio.clamp(min, max)
    } else {
        min
    }
}

// Adapted from niri's compute_new_view_offset, using an absolute camera.
// Wm's outer gaps already reserve padding, including at both strip boundaries.
fn fit_offset(current: f64, view: f64, column: ColumnGeometry) -> f64 {
    let left = column.world_x;
    if column.width >= view {
        return left;
    }
    current.clamp(left + column.width - view, left)
}

fn centered_offset(view: f64, column: ColumnGeometry) -> f64 {
    column.world_x - (view - column.width).max(0.0) / 2.0
}

impl Geometry {
    fn build(
        state: &LayoutState,
        settings: &ScrollingLayoutSettings,
        inactive: &HashSet<WindowId>,
        screen: CGRect,
        constraints: HashMap<WindowId, WindowLayoutConstraints>,
        gaps: GapSettings,
    ) -> Self {
        let tiling = compute_tiling_area(screen, &gaps);
        let mut columns = Vec::with_capacity(state.columns.len());
        let mut frames = Vec::with_capacity(state.columns.iter().map(|c| c.windows.len()).sum());
        let constraint = |wid: &WindowId| {
            constraints
                .get(wid)
                .copied()
                .unwrap_or(WindowLayoutConstraints {
                    is_resizable: true,
                    ..Default::default()
                })
                .normalized()
        };
        let mut x = 0.0;
        let active_columns = if inactive.is_empty() {
            state.columns.len()
        } else {
            state
                .columns
                .iter()
                .filter(|c| c.windows.iter().any(|w| !inactive.contains(w)))
                .count()
        };
        for column in &state.columns {
            let active_rows =
                column.windows.iter().enumerate().filter(|(_, w)| !inactive.contains(*w));
            let row_count = if inactive.is_empty() {
                column.windows.len()
            } else {
                active_rows.clone().count()
            };
            if row_count == 0 {
                continue;
            }
            // Expansion is derived geometry; keep the requested width for later.
            let base = if settings.expand_single_column && active_columns == 1 {
                tiling.size.width
            } else {
                column.resolved_width(
                    tiling.size.width,
                    gaps.inner.horizontal,
                    settings,
                    &constraints,
                    inactive,
                )
            };
            let mut min: f64 = 1.0;
            let mut fixed: f64 = 0.0;
            let mut max = f64::INFINITY;
            let mut flexible = false;
            for (_, wid) in active_rows.clone() {
                let c = constraint(wid);
                min = min.max(c.min_width);
                fixed = fixed.max(c.fixed_for_axis(true).unwrap_or(0.0));
                flexible |= c.resizable_for_axis(true);
                if c.max_width > 0.0 {
                    max = max.min(c.max_width);
                }
            }
            let width = if flexible {
                base.min(max).max(min).max(fixed)
            } else {
                min.max(fixed)
            };
            let mut occupied_width = width;
            let available = (tiling.size.height
                - gaps.inner.vertical * row_count.saturating_sub(1) as f64)
                .max(0.0);
            let rows: Vec<_> = active_rows
                .clone()
                .map(|(row, wid)| {
                    let c = constraint(wid);
                    AxisConstraints {
                        min: c.min_height,
                        fixed: c.fixed_for_axis(false),
                        max: (c.max_height > 0.0).then_some(c.max_height),
                        weight: column.height_weights.get(row).copied().unwrap_or(1.0).max(0.001),
                        can_grow: c.resizable_for_axis(false),
                    }
                })
                .collect();
            let heights = solve_axis_lengths(&rows, available);
            let mut y = tiling.origin.y;
            for (geometry_row, (_, &wid)) in active_rows.enumerate() {
                let height = heights[geometry_row];
                let mut size = CGSize::new(width, height);
                let c = constraint(&wid);
                size.width = c.fixed_for_axis(true).unwrap_or(width).max(c.min_width).min(width);
                size.height =
                    c.fixed_for_axis(false).unwrap_or(height).max(c.min_height).min(height);
                if c.max_width > 0.0 {
                    size.width = size.width.min(c.max_width);
                }
                if let Some((requested, accepted)) = c.width_readback
                    && (size.width - requested).abs() <= 1.0
                {
                    size.width = size.width.max(accepted);
                    occupied_width = occupied_width.max(size.width);
                }
                if c.max_height > 0.0 {
                    size.height = size.height.min(c.max_height);
                }
                frames.push((wid, CGRect::new(CGPoint::new(x, y), size)));
                y += height + gaps.inner.vertical;
            }
            columns.push(ColumnGeometry {
                id: column.id,
                world_x: x,
                width: occupied_width,
            });
            x += occupied_width + gaps.inner.horizontal;
        }
        let mut geometry = Self {
            screen,
            tiling,
            gaps,
            constraints,
            columns,
            frames: frames.into(),
            bounds: (0.0, 0.0),
            snaps: Vec::new(),
        };
        // The bounds are resting positions, not topology-derived column indices.
        geometry.snaps = geometry.snap_points(settings);
        if !geometry.snaps.is_empty() {
            geometry.bounds = geometry
                .snaps
                .iter()
                .fold((f64::INFINITY, f64::NEG_INFINITY), |(min, max), snap| {
                    (min.min(snap.offset), max.max(snap.offset))
                });
        }
        geometry
    }

    fn matches(
        &self,
        screen: CGRect,
        constraints: &HashMap<WindowId, WindowLayoutConstraints>,
        gaps: &GapSettings,
    ) -> bool {
        self.screen == screen && self.constraints == *constraints && self.gaps == *gaps
    }

    fn column(&self, id: ColumnId) -> Option<ColumnGeometry> {
        self.columns.iter().find(|c| c.id == id).copied()
    }

    fn snap_points(&self, _settings: &ScrollingLayoutSettings) -> Vec<SnapPoint> {
        let Some(first) = self.columns.first() else {
            return Vec::new();
        };
        let view = self.tiling.size.width;
        let last = self.columns.last().unwrap();
        let left = first.world_x;
        let right = last.world_x + last.width - view;
        let mut points = vec![SnapPoint { offset: left, column: 0 }, SnapPoint {
            offset: right,
            column: self.columns.len() - 1,
        }];
        for (index, column) in self.columns.iter().enumerate() {
            for offset in [column.world_x, column.world_x + column.width - view] {
                if left < offset && offset < right {
                    points.push(SnapPoint { offset, column: index });
                }
            }
        }
        points
    }

    fn anchor_offset(&self, index: usize, alignment: ScrollingAlignment) -> f64 {
        let column = self.columns[index];
        if column.width >= self.tiling.size.width {
            return column.world_x;
        }
        // Preserve Wm's anchored first/last-column policy.
        if self.columns.len() > 1 {
            if index == 0 {
                return column.world_x;
            }
            if index + 1 == self.columns.len() {
                return column.world_x + column.width - self.tiling.size.width;
            }
        }
        match alignment {
            ScrollingAlignment::Left => column.world_x,
            ScrollingAlignment::Center => centered_offset(self.tiling.size.width, column),
            ScrollingAlignment::Right => column.world_x + column.width - self.tiling.size.width,
        }
    }
}

/// Recent camera deltas in pixels, independent of viewport rebasing.
#[derive(Clone, Debug, Default)]
struct MotionHistory {
    samples: VecDeque<(Duration, f64)>,
    visual_samples: VecDeque<(Duration, f64)>,
    raw_overscroll: f64,
    edge_seed: f64,
    edge_limit: f64,
}
impl MotionHistory {
    fn begin(&mut self, offset: &mut f64, bounds: (f64, f64), width: f64) {
        self.samples.clear();
        self.samples.reserve(64);
        self.visual_samples.clear();
        self.visual_samples.reserve(64);
        self.raw_overscroll = 0.0;
        let bounded = offset.clamp(bounds.0, bounds.1);
        let visible_excess = *offset - bounded;
        self.edge_limit = resistance_limit(width).max(2.0 * visible_excess.abs());
        // A re-grab retains the drawn edge displacement without counting it as a new swipe.
        self.edge_seed = if visible_excess == 0.0 {
            0.0
        } else {
            self.edge_limit * visible_excess / (self.edge_limit - visible_excess.abs())
        };
        self.raw_overscroll = self.edge_seed;
        *offset = bounded;
    }

    fn limit(&self, width: f64) -> f64 {
        if self.edge_limit > 0.0 {
            self.edge_limit
        } else {
            resistance_limit(width)
        }
    }

    fn rendered_offset(&self, offset: f64, width: f64) -> f64 {
        offset + resisted_overflow(self.raw_overscroll, self.limit(width))
    }

    fn handoff_overscroll(&self) -> f64 {
        if self.raw_overscroll.signum() == self.edge_seed.signum() {
            self.raw_overscroll
                - self.raw_overscroll.signum() * self.edge_seed.abs().min(self.raw_overscroll.abs())
        } else {
            self.raw_overscroll
        }
    }

    fn push(&mut self, delta: f64, time: Duration) -> bool {
        self.push_movement(delta, delta, time)
    }

    fn push_movement(&mut self, logical: f64, visual: f64, time: Duration) -> bool {
        if self.samples.back().is_some_and(|(last, _)| time < *last) {
            return false;
        }
        Self::push_sample(&mut self.samples, logical, time);
        Self::push_sample(&mut self.visual_samples, visual, time);
        true
    }

    fn push_sample(samples: &mut VecDeque<(Duration, f64)>, delta: f64, time: Duration) {
        // macOS reports stationary contacts continuously; retain one fresh idle
        // anchor so that a pause before a new flick does not dilute that flick.
        if let Some((last_t, last_d)) = samples.back_mut()
            && *last_t == time
        {
            *last_d += delta;
        } else if delta == 0.0
            && let Some((last, 0.0)) = samples.back_mut()
        {
            *last = time;
        } else {
            if samples.len() == 64 {
                samples.pop_front();
            }
            samples.push_back((time, delta));
        }
        while samples
            .front()
            .is_some_and(|(first, _)| time.saturating_sub(*first) > Duration::from_millis(150))
        {
            samples.pop_front();
        }
    }

    fn update(
        &mut self,
        offset: &mut f64,
        bounds: (f64, f64),
        width: f64,
        delta: f64,
        time: Duration,
    ) -> Option<f64> {
        if !delta.is_finite() {
            return None;
        }
        let raw = *offset + self.raw_overscroll + delta;
        let bounded = raw.clamp(bounds.0, bounds.1);
        let moved = bounded - *offset;
        let overflow = raw - bounded;
        let reset_seed = overflow == 0.0 || overflow.signum() != self.edge_seed.signum();
        let next_limit = if reset_seed {
            resistance_limit(width)
        } else {
            self.limit(width)
        };
        let visual_moved = moved + resisted_overflow(overflow, next_limit)
            - resisted_overflow(self.raw_overscroll, self.limit(width));
        if !self.push_movement(moved, visual_moved, time) {
            return None;
        }
        if reset_seed {
            self.edge_seed = 0.0;
            self.edge_limit = next_limit;
        }
        self.raw_overscroll = overflow;
        *offset = bounded;
        Some(moved)
    }

    fn velocity(&self) -> f64 { Self::sample_velocity(&self.samples) }

    fn visual_velocity(&self) -> f64 { Self::sample_velocity(&self.visual_samples) }

    fn sample_velocity(samples: &VecDeque<(Duration, f64)>) -> f64 {
        let (Some(&(first, _)), Some(&(last, _))) = (samples.front(), samples.back()) else {
            return 0.0;
        };
        let dt = last.saturating_sub(first).as_secs_f64();
        if dt > 0.0 {
            samples.iter().map(|(_, delta)| delta).sum::<f64>() / dt
        } else {
            0.0
        }
    }
}

fn resistance_limit(width: f64) -> f64 { (width * 0.04).min(48.0) }

fn resisted_overflow(raw: f64, limit: f64) -> f64 {
    if limit <= 0.0 {
        return 0.0;
    }
    limit * raw / (limit + raw.abs())
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(from = "StoredLayoutState")]
struct LayoutState {
    columns: Vec<Column>,
    active_column: usize,
    next_column_id: u64,
    #[serde(default)]
    viewport: Viewport,
    #[serde(skip)]
    geometry: Option<Geometry>,
    #[serde(skip)]
    rebase: f64,
    #[serde(skip)]
    presented_world: Option<StripGeometry>,
    #[serde(skip)]
    motion: MotionHistory,
    // Only semantic restoration survives operations; no pending render-time actions.
    transient_restore: Option<ViewBookmark>,
    fullscreen_restore: Option<ViewBookmark>,
    #[serde(skip)]
    restored_view: Option<ViewBookmark>,
    #[serde(skip)]
    awaiting_active_column: bool,
    fullscreen: HashSet<WindowId>,
    fullscreen_within_gaps: HashSet<WindowId>,
}

// Store the camera relative to its active column as well as its absolute
// position. On another display, the first preparation rebases it using the new
// geometry. Serialize borrowed fields so saving does not clone geometry/maps.
impl Serialize for LayoutState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut stored = serializer.serialize_struct("LayoutState", 9)?;
        stored.serialize_field("columns", &self.columns)?;
        stored.serialize_field("active_column", &self.active_column)?;
        stored.serialize_field("next_column_id", &self.next_column_id)?;
        let current = self.viewport.offset();
        let bounds = match self.viewport {
            Viewport::Gesture(_) => self.geometry.as_ref().map(|g| g.bounds),
            Viewport::Animation(_) => self.camera_bounds(),
            _ => None,
        };
        let offset = bounds.map_or(current, |(min, max)| current.clamp(min, max));
        stored.serialize_field("viewport", &offset)?;
        let anchor = self.restored_view.clone().or_else(|| self.bookmark()).map(|mut anchor| {
            anchor.relative_offset += offset - current;
            anchor
        });
        stored.serialize_field("view_anchor", &anchor)?;
        stored.serialize_field("transient_restore", &self.transient_restore)?;
        stored.serialize_field("fullscreen_restore", &self.fullscreen_restore)?;
        stored.serialize_field("fullscreen", &self.fullscreen)?;
        stored.serialize_field("fullscreen_within_gaps", &self.fullscreen_within_gaps)?;
        stored.end()
    }
}

// Released snapshots on main store selected, column_width_ratio, node_id,
// width_offset and width_overridden. Keep their migration at this boundary;
// current snapshots use the same flat representation.
#[derive(Deserialize, Default)]
#[serde(default)]
struct StoredLayoutState {
    columns: Vec<StoredColumn>,
    active_column: usize,
    next_column_id: u64,
    viewport: Viewport,
    view_anchor: Option<ViewBookmark>,
    transient_restore: Option<ViewBookmark>,
    fullscreen_restore: Option<ViewBookmark>,
    fullscreen: HashSet<WindowId>,
    fullscreen_within_gaps: HashSet<WindowId>,
    selected: Option<WindowId>,
    column_width_ratio: f64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct StoredColumn {
    #[serde(alias = "node_id")]
    id: u64,
    windows: Vec<WindowId>,
    active_window: usize,
    width: ColumnWidth,
    height_weights: Vec<f64>,
    width_offset: f64,
    width_overridden: bool,
}

impl From<StoredLayoutState> for LayoutState {
    fn from(stored: StoredLayoutState) -> Self {
        let mut next = stored.next_column_id.max(2);
        for column in &stored.columns {
            next = next.max(column.id.saturating_add(2));
        }
        let base = if stored.column_width_ratio > 0.0 {
            stored.column_width_ratio
        } else {
            0.7
        };
        let columns = stored
            .columns
            .into_iter()
            .filter(|c| !c.windows.is_empty())
            .map(|mut c| {
                if c.id == 0 {
                    c.id = next;
                    next += 2;
                }
                c.height_weights.resize(c.windows.len(), 1.0);
                let width = if c.width_overridden || c.width_offset != 0.0 {
                    ColumnWidth::Proportion(base + c.width_offset)
                } else {
                    c.width
                };
                Column {
                    id: ColumnId(c.id),
                    active_window: c.active_window.min(c.windows.len() - 1),
                    windows: c.windows,
                    width,
                    height_weights: c.height_weights,
                }
            })
            .collect::<Vec<_>>();
        let active_column = stored.active_column.min(columns.len().saturating_sub(1));
        let mut state = Self {
            columns,
            active_column,
            next_column_id: next,
            viewport: stored.viewport,
            geometry: None,
            rebase: 0.,
            presented_world: None,
            motion: MotionHistory::default(),
            transient_restore: stored.transient_restore,
            fullscreen_restore: stored.fullscreen_restore,
            restored_view: stored.view_anchor,
            awaiting_active_column: false,
            fullscreen: stored.fullscreen,
            fullscreen_within_gaps: stored.fullscreen_within_gaps,
        };
        if let Some(window) = stored.selected {
            state.activate(window);
        }
        state
    }
}

impl LayoutState {
    fn strip_geometry(&self) -> Option<StripGeometry> {
        let geometry = self.geometry.as_ref()?;
        (self.fullscreen.is_empty() && self.fullscreen_within_gaps.is_empty()).then(|| {
            StripGeometry {
                frames: geometry.frames.clone(),
                origin: geometry.tiling.origin.x - self.rebase,
                viewport: self.viewport.offset() - self.rebase,
            }
        })
    }

    fn selected(&self, inactive: &HashSet<WindowId>) -> Option<WindowId> {
        let (col, row) = self.selected_location(inactive)?;
        Some(self.columns[col].windows[row])
    }

    fn selected_location(&self, inactive: &HashSet<WindowId>) -> Option<(usize, usize)> {
        let index = self.available_column(inactive)?;
        let column = &self.columns[index];
        let row = if column.selected().is_some_and(|w| !inactive.contains(&w)) {
            column.active_window
        } else {
            column.windows.iter().position(|w| !inactive.contains(w))?
        };
        Some((index, row))
    }

    fn available_column(&self, inactive: &HashSet<WindowId>) -> Option<usize> {
        if self.awaiting_active_column {
            return self.nearest_column(|col| col.windows.iter().any(|w| !inactive.contains(w)));
        }
        self.columns.get(self.active_column).map(|_| self.active_column)
    }

    fn nearest_column(&self, mut available: impl FnMut(&Column) -> bool) -> Option<usize> {
        (self.active_column..self.columns.len())
            .chain((0..self.active_column).rev())
            .find(|&index| available(&self.columns[index]))
    }

    fn select_available_column(
        &mut self,
        preferred: Option<ColumnId>,
        inactive: &HashSet<WindowId>,
    ) -> Option<ColumnId> {
        let preferred = preferred.and_then(|id| self.columns.iter().position(|c| c.id == id));
        let available = |column: &Column| column.windows.iter().any(|w| !inactive.contains(w));
        let index = preferred
            .filter(|&index| available(&self.columns[index]))
            .or_else(|| self.nearest_column(available))?;
        self.active_column = index;
        Some(self.columns[index].id)
    }

    fn locate(&self, wid: WindowId) -> Option<(usize, usize)> {
        self.columns.iter().enumerate().find_map(|(col, column)| {
            column.windows.iter().position(|&w| w == wid).map(|row| (col, row))
        })
    }

    fn all_windows(&self) -> Vec<WindowId> {
        self.columns.iter().flat_map(|c| c.windows.iter().copied()).collect()
    }

    fn activate(&mut self, wid: WindowId) -> bool {
        let Some((col, row)) = self.locate(wid) else {
            return false;
        };
        if self.awaiting_active_column && self.active_column != col {
            self.restored_view = None;
            self.awaiting_active_column = false;
        }
        self.active_column = col;
        self.columns[col].active_window = row;
        true
    }

    fn restore_fullscreen_view(&mut self) -> bool {
        let fullscreen = self.columns.get(self.active_column).is_some_and(|column| {
            column.windows.iter().any(|wid| {
                self.fullscreen.contains(wid) || self.fullscreen_within_gaps.contains(wid)
            })
        });
        !fullscreen && self.fullscreen_restore.take().is_some_and(|bookmark| self.restore(bookmark))
    }

    fn prepare_geometry(
        &mut self,
        settings: &ScrollingLayoutSettings,
        inactive: &HashSet<WindowId>,
        screen: CGRect,
        constraints: &HashMap<WindowId, WindowLayoutConstraints>,
        gaps: &GapSettings,
    ) {
        if self.geometry.as_ref().is_some_and(|g| g.matches(screen, constraints, gaps)) {
            return;
        }
        let bookmark = self.bookmark();
        let initial = matches!(self.viewport, Viewport::Uninitialized);
        if settings.preserve_window_sizes {
            for column in &mut self.columns {
                if matches!(column.width, ColumnWidth::Default)
                    && column.windows.len() == 1
                    && let Some(width) = column.preserved_width(constraints, inactive)
                {
                    column.width = ColumnWidth::Fixed(width);
                }
            }
        }
        self.geometry = Some(Geometry::build(
            self,
            settings,
            inactive,
            screen,
            constraints.clone(),
            gaps.clone(),
        ));
        if let Some(bookmark) = bookmark
            && let Some(column) = self.geometry.as_ref().unwrap().column(bookmark.column)
        {
            let old = self.viewport.offset();
            let delta = column.world_x + bookmark.relative_offset - old;
            self.rebase += delta;
            self.viewport.rebase(delta);
        }
        self.reconcile_camera_bounds();
        self.reconcile_restored_view(settings);
        if initial {
            self.viewport = Viewport::Static(0.0);
            if self.geometry.as_ref().unwrap().columns.len() == 1 {
                let g = self.geometry.as_ref().unwrap();
                self.viewport = Viewport::Static(g.anchor_offset(0, settings.alignment));
            } else {
                self.reveal(settings);
            }
            self.viewport = Viewport::Static(self.viewport.offset());
        }
    }

    fn camera_bounds(&self) -> Option<(f64, f64)> {
        let g = self.geometry.as_ref()?;
        let Some(column) = self.columns.get(self.active_column).and_then(|c| g.column(c.id)) else {
            return Some(g.bounds);
        };
        // Explicit width changes may leave blank space before the first or after the last column.
        let left = column.world_x + (column.width - g.tiling.size.width).min(0.0);
        Some((g.bounds.0.min(left), g.bounds.1.max(column.world_x)))
    }

    fn reconcile_camera_bounds(&mut self) {
        let bounds = self.camera_bounds();
        if let (Viewport::Animation(spring), Some((min, max))) = (&mut self.viewport, bounds) {
            let target = spring.target.clamp(min, max);
            if target != spring.target {
                let now = Instant::now().max(spring.sampled);
                let (_, velocity) = spring.position_velocity(now);
                spring.from = spring.current;
                spring.velocity = velocity;
                spring.target = target;
                spring.started = now;
                spring.sampled = now;
            }
        }
    }

    fn bookmark(&self) -> Option<ViewBookmark> {
        let id = self.columns.get(self.active_column)?.id;
        let x = self.geometry.as_ref()?.column(id)?.world_x;
        Some(ViewBookmark {
            column: id,
            relative_offset: self.viewport.offset() - x,
        })
    }

    fn reconcile_restored_view(&mut self, settings: &ScrollingLayoutSettings) {
        let Some(g) = &self.geometry else { return };
        let column = self.columns.get(self.active_column);
        if self.awaiting_active_column {
            if column.and_then(|col| g.column(col.id)).is_none() {
                self.reveal(settings);
                return;
            }
            self.awaiting_active_column = false;
        }
        if let Some(bookmark) = self.restored_view.take()
            && column.is_some_and(|col| col.id == bookmark.column)
            && let Some(column) = g.column(bookmark.column)
        {
            self.viewport
                .rebase(column.world_x + bookmark.relative_offset - self.viewport.offset());
        }
    }

    fn restore(&mut self, bookmark: ViewBookmark) -> bool {
        let Some(index) = self.columns.iter().position(|c| c.id == bookmark.column) else {
            return false;
        };
        self.active_column = index;
        if let Some(g) = &self.geometry
            && let Some(column) = g.column(bookmark.column)
        {
            let view = g.tiling.size.width;
            self.viewport.set_target(fit_offset(
                column.world_x + bookmark.relative_offset,
                view,
                column,
            ));
        }
        true
    }

    fn reveal(&mut self, _settings: &ScrollingLayoutSettings) {
        let Some(g) = &self.geometry else {
            return;
        };
        let index = if self.awaiting_active_column {
            self.nearest_column(|column| g.column(column.id).is_some())
        } else {
            Some(self.active_column)
        };
        let Some(column) = index.and_then(|i| self.columns.get(i)).and_then(|c| g.column(c.id))
        else {
            return;
        };
        let target = match &self.viewport {
            Viewport::Animation(s) => s.target,
            _ => self.viewport.offset(),
        };
        let offset = fit_offset(target, g.tiling.size.width, column);
        if matches!(&self.viewport, Viewport::Animation(s) if s.target == offset) {
            return;
        }
        self.viewport.set_target(offset);
    }

    fn mutate_width(
        &mut self,
        settings: &ScrollingLayoutSettings,
        inactive: &HashSet<WindowId>,
        anchor: HorizontalResizeAnchor,
        edit: impl FnOnce(&mut Self),
    ) {
        let old_column = self
            .columns
            .get(self.active_column)
            .and_then(|column| self.geometry.as_ref()?.column(column.id));
        let target = self.viewport.target_offset();
        let fullscreen = self.selected(inactive).is_some_and(|window| {
            self.fullscreen.contains(&window) || self.fullscreen_within_gaps.contains(&window)
        });
        self.mutate(settings, inactive, edit);
        if !fullscreen
            && let Some(old) = old_column
            && let Some(g) = &self.geometry
            && let Some(new) = g.column(old.id)
        {
            let width_delta = match anchor {
                HorizontalResizeAnchor::Left => 0.0,
                HorizontalResizeAnchor::Right => new.width - old.width,
            };
            self.viewport.set_target(fit_offset(
                target + new.world_x - old.world_x + width_delta,
                g.tiling.size.width,
                new,
            ));
        } else {
            self.reveal(settings);
        }
    }

    /// All topology/sizing edits use this transaction. With screen_x = world_x -
    /// camera, the camera changes by NEW world_x - OLD world_x. Rebase the free
    /// gesture as well, without losing its recent velocity samples.
    fn mutate<R>(
        &mut self,
        settings: &ScrollingLayoutSettings,
        inactive: &HashSet<WindowId>,
        edit: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let window = self.selected(inactive);
        let id = self.columns.get(self.active_column).map(|c| c.id);
        let old_x = id.and_then(|id| self.geometry.as_ref()?.column(id)).map(|c| c.world_x);
        let result = edit(self);
        if let Some(old) = self.geometry.take() {
            self.geometry = Some(Geometry::build(
                self,
                settings,
                inactive,
                old.screen,
                old.constraints,
                old.gaps,
            ));
            let anchor = window
                .and_then(|wid| self.locate(wid))
                .map(|(col, _)| self.columns[col].id)
                .or_else(|| id.filter(|id| self.columns.iter().any(|c| c.id == *id)));
            if let (Some(old_x), Some(new)) =
                (old_x, anchor.and_then(|id| self.geometry.as_ref()?.column(id)))
            {
                let delta = new.world_x - old_x;
                self.rebase += delta;
                self.viewport.rebase(delta);
            }
            self.reconcile_restored_view(settings);
        }
        self.reconcile_camera_bounds();
        if self.columns.is_empty() {
            self.viewport = Viewport::Static(0.0);
        }
        result
    }

    fn new_column(&mut self, index: usize, wid: WindowId, width: ColumnWidth, weight: f64) {
        self.next_column_id = self.next_column_id.max(2);
        let id = ColumnId(self.next_column_id);
        self.next_column_id += 2; // Even container IDs never collide with odd window IDs.
        self.columns.insert(index.min(self.columns.len()), Column {
            id,
            windows: vec![wid],
            active_window: 0,
            width,
            height_weights: vec![weight],
        });
        self.activate(wid);
    }

    /// Detach without destroying sizing/fullscreen metadata; shared by every transfer.
    fn detach(
        &mut self,
        wid: WindowId,
        inactive: &HashSet<WindowId>,
    ) -> Option<(ColumnWidth, f64)> {
        let (col, row) = self.locate(wid)?;
        let selected = self.selected(inactive).filter(|_| !self.awaiting_active_column);
        let column = &mut self.columns[col];
        let width = column.width;
        column.windows.remove(row);
        let weight = column.height_weights.remove(row);
        if row < column.active_window {
            column.active_window -= 1;
        }
        column.active_window = column.active_window.min(column.windows.len().saturating_sub(1));
        if column.windows.is_empty() {
            self.columns.remove(col);
            if col < self.active_column {
                self.active_column -= 1;
            }
        }
        self.active_column = self.active_column.min(self.columns.len().saturating_sub(1));
        if let Some(selected) = selected.filter(|&w| w != wid) {
            self.activate(selected);
        }
        Some((width, weight))
    }

    fn transfer(
        &mut self,
        source: WindowId,
        target: WindowId,
        action: WindowDropAction,
        inactive: &HashSet<WindowId>,
    ) -> bool {
        if source == target || self.locate(source).is_none() || self.locate(target).is_none() {
            return false;
        }
        let (width, weight) = self.detach(source, inactive).unwrap();
        let (col, row) = self.locate(target).unwrap();
        match action {
            WindowDropAction::Stack | WindowDropAction::Insert(Direction::Up | Direction::Down) => {
                let row = row + usize::from(action != WindowDropAction::Insert(Direction::Up));
                let column = &mut self.columns[col];
                if row <= column.active_window {
                    column.active_window += 1;
                }
                column.windows.insert(row, source);
                column.height_weights.insert(row, weight);
            }
            WindowDropAction::Insert(direction @ (Direction::Left | Direction::Right)) => {
                self.new_column(
                    col + usize::from(direction == Direction::Right),
                    source,
                    width,
                    weight,
                );
            }
            _ => unreachable!("move and swap handled before transfer"),
        }
        self.activate(source);
        true
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct ScrollingLayoutSystem {
    #[serde(skip)]
    inactive: HashSet<WindowId>,
    layouts: slotmap::SlotMap<LayoutId, LayoutState>,
    #[serde(skip)]
    pub(super) settings: ScrollingLayoutSettings,
}

impl ScrollingLayoutSystem {
    fn selected_mut<'a>(
        layouts: &'a mut slotmap::SlotMap<LayoutId, LayoutState>,
        layout: LayoutId,
        inactive: &HashSet<WindowId>,
    ) -> Option<(&'a mut LayoutState, usize, usize)> {
        let state = layouts.get_mut(layout)?;
        let (column, row) = state.selected_location(inactive)?;
        if state.awaiting_active_column {
            state.activate(state.columns[column].windows[row]);
        }
        Some((state, column, row))
    }

    pub fn new(settings: &ScrollingLayoutSettings) -> Self {
        let mut system = Self::default();
        system.update_settings(settings);
        system
    }

    pub(crate) fn defer_restored_windows(&mut self) {
        for layout in self.layouts.values_mut() {
            self.inactive.extend(layout.columns.iter().flat_map(|column| &column.windows));
            layout.awaiting_active_column = !layout.columns.is_empty();
        }
    }

    pub fn update_settings(&mut self, settings: &ScrollingLayoutSettings) {
        self.settings = settings.clone();
        self.settings.per_display.clear();
        for state in self.layouts.values_mut() {
            state.mutate(&self.settings, &self.inactive, |_| {});
        }
    }

    pub fn update_width_settings(&mut self, (ratio, min, max): (f64, f64, f64)) {
        if (ratio, min, max) == self.configured_widths() {
            return;
        }
        self.settings.column_width_ratio = ratio;
        self.settings.min_column_width_ratio = min;
        self.settings.max_column_width_ratio = max;
        for state in self.layouts.values_mut() {
            state.mutate(&self.settings, &self.inactive, |_| {});
        }
    }

    pub(crate) fn configured_widths(&self) -> (f64, f64, f64) {
        (
            self.settings.column_width_ratio,
            self.settings.min_column_width_ratio,
            self.settings.max_column_width_ratio,
        )
    }

    pub(crate) fn preserved_window_width(&self, layout: LayoutId, window: WindowId) -> Option<f64> {
        let state = self.layouts.get(layout)?;
        let (index, _) = state.locate(window)?;
        let column = &state.columns[index];
        let geometry = state.geometry.as_ref()?;
        if column.windows.len() == 1
            && let Some(width) = column.preserved_width(&geometry.constraints, &self.inactive)
        {
            return Some(width);
        }
        if !self.settings.expand_single_column || geometry.columns.len() != 1 {
            return None;
        }
        (column.id == geometry.columns[0].id).then(|| {
            column.resolved_width(
                geometry.tiling.size.width,
                geometry.gaps.inner.horizontal,
                &self.settings,
                &geometry.constraints,
                &self.inactive,
            )
        })
    }

    fn insert(&mut self, layout: LayoutId, wid: WindowId) {
        let Some(state) = self.layouts.get_mut(layout) else {
            return;
        };
        if state.locate(wid).is_some() {
            return;
        }
        let bookmark = state.bookmark();
        state.mutate(&self.settings, &self.inactive, |state| {
            let index = if self.settings.base.window_insertion_point.unwrap_or_default()
                == WindowInsertionPoint::EndOfTree
            {
                state.columns.len()
            } else {
                state.selected_location(&self.inactive).map_or(0, |(col, _)| col + 1)
            };
            state.new_column(index, wid, ColumnWidth::Default, 1.0);
        });
        state.transient_restore = bookmark;
        state.reveal(&self.settings);
    }

    fn remove_from_state(
        state: &mut LayoutState,
        settings: &ScrollingLayoutSettings,
        wid: WindowId,
        inactive: &HashSet<WindowId>,
    ) {
        let Some((col, _)) = state.locate(wid) else {
            return;
        };
        let active_removed = col == state.active_column && state.selected(inactive) == Some(wid);
        let column_removed = state.columns[col].windows.len() == 1;
        if column_removed && state.awaiting_active_column && state.active_column == col {
            state.awaiting_active_column = false;
            state.restored_view = None;
        }
        let restore = if active_removed && column_removed {
            state.transient_restore.take()
        } else {
            None
        };
        let was_fullscreen =
            state.fullscreen.remove(&wid) | state.fullscreen_within_gaps.remove(&wid);
        let selected_column = state.mutate(settings, inactive, |state| {
            state.detach(wid, inactive);
            if active_removed {
                state.select_available_column(restore.as_ref().map(|b| b.column), inactive)
            } else {
                None
            }
        });
        let restored = restore
            .filter(|bookmark| Some(bookmark.column) == selected_column)
            .is_some_and(|bookmark| state.restore(bookmark));
        let restored_fullscreen = was_fullscreen && state.restore_fullscreen_view();
        if active_removed && !restored && !restored_fullscreen {
            state.reveal(settings);
        }
        if state
            .transient_restore
            .as_ref()
            .is_some_and(|b| !state.columns.iter().any(|c| c.id == b.column))
        {
            state.transient_restore = None;
        }
    }

    pub(crate) fn calculate_frames(
        &self,
        layout: LayoutId,
        screen: CGRect,
        constraints: &HashMap<WindowId, WindowLayoutConstraints>,
        gaps: &GapSettings,
        park: bool,
    ) -> Vec<(WindowId, CGRect)> {
        let Some(state) = self.layouts.get(layout) else {
            return Vec::new();
        };
        if let Some(g) = state.geometry.as_ref().filter(|g| g.matches(screen, constraints, gaps)) {
            return Self::translate_frames(state, g, park).collect();
        }
        let mut fallback = state.clone();
        fallback.prepare_geometry(&self.settings, &self.inactive, screen, constraints, gaps);
        Self::translate_frames(&fallback, fallback.geometry.as_ref().unwrap(), park).collect()
    }

    fn translate_frames<'a>(
        state: &'a LayoutState,
        g: &'a Geometry,
        park: bool,
    ) -> impl Iterator<Item = (WindowId, CGRect)> + 'a {
        let offset = state.viewport.offset();
        g.frames.iter().map(move |&(wid, mut frame)| {
            frame = translate_frame(frame, offset, g.tiling, g.screen, park);
            frame = frame.round();
            if state.fullscreen.contains(&wid) {
                frame = g.screen;
            } else if state.fullscreen_within_gaps.contains(&wid) {
                frame = g.tiling;
            }
            (wid, frame)
        })
    }

    pub(crate) fn presentation(
        &self,
        layout: LayoutId,
    ) -> Option<(ViewportPresentation, Vec<(WindowId, CGRect, bool)>)> {
        let state = self.layouts.get(layout)?;
        let g = state.geometry.as_ref()?;
        let mut motion = state.motion.clone();
        motion.samples.reserve(64_usize.saturating_sub(motion.samples.len()));
        motion
            .visual_samples
            .reserve(64_usize.saturating_sub(motion.visual_samples.len()));
        let camera = ViewportPresentation {
            viewport: state.viewport.clone(),
            motion: Arc::new(Mutex::new(motion)),
            bounds: g.bounds,
            gesture_bounds: None,
            width: g.tiling.size.width,
            tiling: g.tiling,
            screen: g.screen,
            rebase: state.rebase,
            world: state.strip_geometry(),
            previous_world: state.presented_world.clone(),
        };
        let frames = g
            .frames
            .iter()
            .map(|&(wid, frame)| {
                if state.fullscreen.contains(&wid) {
                    (wid, g.screen, true)
                } else if state.fullscreen_within_gaps.contains(&wid) {
                    (wid, g.tiling, true)
                } else {
                    (wid, frame.round(), false)
                }
            })
            .collect();
        Some((camera, frames))
    }

    pub(crate) fn record_static_strip(&mut self, layout: LayoutId) {
        if let Some(state) = self.layouts.get_mut(layout) {
            state.presented_world = state.strip_geometry();
        }
    }

    pub(crate) fn commit_presented_viewport(&mut self, layout: LayoutId, p: &PresentedViewport) {
        if let Some(state) = self.layouts.get_mut(layout) {
            state.presented_world = p.world.clone();
            state.viewport = if p.gesturing {
                Viewport::Gesture(p.offset)
            } else if p.offset != p.target {
                let mut spring =
                    CameraSpring::new(p.rendered_offset, p.target, p.velocity, p.timestamp);
                spring.omega = p.omega.unwrap_or(spring.omega);
                Viewport::Animation(spring)
            } else {
                Viewport::Static(p.offset)
            };
            state.motion = p.motion.lock().clone();
        }
    }

    /// Legacy normalized strip delta; boundary recognition is owned by the caller.
    pub fn scroll_by_delta(&mut self, layout: LayoutId, delta: f64) -> Option<(Direction, f64)> {
        if !delta.is_finite() {
            return None;
        }
        let (state, column, _) = Self::selected_mut(&mut self.layouts, layout, &self.inactive)?;
        let g = state.geometry.as_ref()?;
        let column = g.column(state.columns[column].id)?;
        let step = column.width + g.gaps.inner.horizontal;
        let raw = state.viewport.offset() + delta * step;
        state.viewport.set_target(raw.clamp(g.bounds.0, g.bounds.1));
        if raw < g.bounds.0 {
            Some((Direction::Left, (g.bounds.0 - raw) / step))
        } else if raw > g.bounds.1 {
            Some((Direction::Right, (raw - g.bounds.1) / step))
        } else {
            None
        }
    }

    pub fn viewport_gesture_available(&self, layout: LayoutId) -> bool {
        self.layouts.get(layout).is_some_and(|state| {
            state.geometry.is_some()
                && state.selected(&self.inactive).is_some_and(|wid| {
                    !state.fullscreen.contains(&wid) && !state.fullscreen_within_gaps.contains(&wid)
                })
        })
    }

    pub fn begin_viewport_gesture(&mut self, layout: LayoutId, now: Instant) -> bool {
        if !self.viewport_gesture_available(layout) {
            return false;
        }
        let (state, _, _) = Self::selected_mut(&mut self.layouts, layout, &self.inactive).unwrap();
        state.transient_restore = None;
        if matches!(state.viewport, Viewport::Gesture(_)) {
            return false;
        }
        state.viewport.sample(now, 1.0);
        let mut offset = state.viewport.offset();
        state.motion.begin(
            &mut offset,
            state.geometry.as_ref().unwrap().bounds,
            state.geometry.as_ref().unwrap().tiling.size.width,
        );
        state.viewport = Viewport::Gesture(offset);
        true
    }

    /// Pixel deltas, independent of any native input source; focus stays fixed.
    pub fn update_viewport_gesture(
        &mut self,
        layout: LayoutId,
        delta: f64,
        timestamp: Duration,
    ) -> Option<f64> {
        if !delta.is_finite() {
            return None;
        }
        let state = self.layouts.get_mut(layout)?;
        let Viewport::Gesture(offset) = &mut state.viewport else {
            return None;
        };
        let g = state.geometry.as_ref()?;
        state.motion.update(offset, g.bounds, g.tiling.size.width, delta, timestamp)
    }

    /// Normalize only at the layout boundary, using cached working geometry.
    pub fn update_viewport_gesture_normalized(
        &mut self,
        layout: LayoutId,
        delta: f64,
        timestamp: Duration,
    ) -> Option<f64> {
        let width = self.layouts.get(layout)?.geometry.as_ref()?.tiling.size.width;
        self.update_viewport_gesture(layout, delta * width, timestamp)
    }

    /// Release projection is niri's exponential touchpad deceleration, in camera pixels.
    pub fn end_viewport_gesture(
        &mut self,
        layout: LayoutId,
        timestamp: Duration,
        animate: bool,
    ) -> Option<ViewportRelease> {
        let state = self.layouts.get_mut(layout)?;
        let Viewport::Gesture(offset) = state.viewport else {
            return None;
        };
        if !state.motion.push(0.0, timestamp) {
            return None;
        }
        let velocity = state.motion.velocity();
        let visual_velocity = state.motion.visual_velocity();
        let rendered_offset =
            state.motion.rendered_offset(offset, state.geometry.as_ref()?.tiling.size.width);
        let projected = offset - velocity / (1000.0 * 0.997_f64.ln());
        let mut release = self.settle(layout, projected, velocity, true)?;
        release.from_offset = rendered_offset;
        release.velocity = visual_velocity;
        if animate {
            self.layouts[layout].viewport = Viewport::Animation(CameraSpring::new(
                release.from_offset,
                release.offset,
                release.velocity,
                Instant::now(),
            ));
        }
        Some(release)
    }

    /// Settle where cancellation occurred, with no artificial fling or focus change.
    pub fn cancel_viewport_gesture(&mut self, layout: LayoutId) {
        if let Some(state) = self.layouts.get_mut(layout)
            && matches!(state.viewport, Viewport::Gesture(_) | Viewport::Animation(_))
        {
            let offset = state.viewport.offset();
            let offset =
                state.geometry.as_ref().map_or(offset, |g| offset.clamp(g.bounds.0, g.bounds.1));
            state.viewport = Viewport::Static(offset);
            state.motion = MotionHistory::default();
        }
    }

    /// Settle a cancelled gesture on the active workspace to the nearest snap
    /// column with zero fling velocity so windows never strand mid-column.
    pub fn snap_cancelled_viewport_gesture(
        &mut self,
        layout: LayoutId,
        animate: bool,
    ) -> Option<ViewportRelease> {
        let state = self.layouts.get_mut(layout)?;
        let Viewport::Gesture(offset) = state.viewport else {
            return None;
        };
        let width = state.geometry.as_ref()?.tiling.size.width;
        let rendered_offset = state.motion.rendered_offset(offset, width);
        let mut release = self.settle(layout, offset, 0.0, false)?;
        release.from_offset = rendered_offset;
        release.velocity = 0.0;
        let state = &mut self.layouts[layout];
        state.motion = MotionHistory::default();
        if animate {
            state.viewport = Viewport::Animation(CameraSpring::new(
                release.from_offset,
                release.offset,
                0.0,
                Instant::now(),
            ));
        }
        Some(release)
    }

    /// Signed travel beyond resting bounds, in working-area widths.
    pub fn gesture_overscroll(&self, layout: LayoutId) -> f64 {
        self.layouts
            .get(layout)
            .and_then(|state| {
                let g = state.geometry.as_ref()?;
                Some(state.motion.handoff_overscroll() / g.tiling.size.width)
            })
            .unwrap_or(0.0)
    }

    fn settle(
        &mut self,
        layout: LayoutId,
        projected: f64,
        velocity: f64,
        _gesture_release: bool,
    ) -> Option<ViewportRelease> {
        let state = self.layouts.get_mut(layout)?;
        let g = state.geometry.as_ref()?;
        let from_offset = state.viewport.offset();
        let snap = g.snaps.iter().min_by(|a, b| {
            (a.offset - projected)
                .abs()
                .total_cmp(&(b.offset - projected).abs())
                .then_with(|| a.offset.total_cmp(&b.offset))
        })?;
        let mut index = snap.column;
        {
            // Choose the furthest fully visible column
            // in the direction of travel.
            index = if projected >= from_offset {
                g.columns
                    .iter()
                    .enumerate()
                    .skip(index + 1)
                    .take_while(|(_, column)| {
                        column.world_x + column.width <= snap.offset + g.tiling.size.width
                    })
                    .last()
                    .map_or(index, |(next, _)| next)
            } else {
                (0..index)
                    .rev()
                    .take_while(|&next| g.columns[next].world_x >= snap.offset)
                    .last()
                    .unwrap_or(index)
            };
        }
        let offset = snap.offset;
        let canonical_index = state.columns.iter().position(|c| c.id == g.columns[index].id)?;
        if canonical_index != state.active_column {
            state.fullscreen_restore = None;
        }
        state.active_column = canonical_index;
        state.transient_restore = None;
        state.viewport.set_target(offset);
        Some(ViewportRelease {
            window: state.selected(&self.inactive)?,
            offset,
            from_offset,
            velocity,
        })
    }

    pub fn snap_to_nearest_column(&mut self, layout: LayoutId) -> Option<WindowId> {
        let offset = self.layouts.get(layout)?.viewport.offset();
        self.settle(layout, offset, 0.0, false).map(|release| release.window)
    }

    pub(crate) fn reveal_selected_column(&mut self, layout: LayoutId) -> bool {
        let Some(state) = self.layouts.get_mut(layout) else {
            return false;
        };
        let previous = state.viewport.target_offset();
        state.reveal(&self.settings);
        state.viewport.target_offset() != previous
    }

    pub fn center_selected_column(&mut self, layout: LayoutId) {
        let Some((state, index, _)) = Self::selected_mut(&mut self.layouts, layout, &self.inactive)
        else {
            return;
        };
        if let Some(g) = &state.geometry
            && let Some(column) = g.column(state.columns[index].id)
        {
            state.viewport.set_target(centered_offset(g.tiling.size.width, column));
        }
    }

    pub fn switch_preset_column_width(
        &mut self,
        layout: LayoutId,
        backwards: bool,
        anchor: HorizontalResizeAnchor,
    ) -> bool {
        let Some((state, col, _)) = Self::selected_mut(&mut self.layouts, layout, &self.inactive)
        else {
            return false;
        };
        let presets = self
            .settings
            .preset_column_widths
            .iter()
            .copied()
            .filter(|r| r.is_finite() && *r > 0.0);
        let Some(first) = presets.clone().next() else {
            return false;
        };
        // The requested proportion remembers the preset even when geometry is constrained.
        let known = match state.columns[col].width {
            ColumnWidth::Proportion(ratio) => {
                presets.clone().position(|preset| (ratio - preset).abs() <= 1e-6)
            }
            _ => None,
        };
        let target = if let Some(index) = known {
            let len = presets.clone().count();
            let next = (index + if backwards { len - 1 } else { 1 }) % len;
            presets.clone().nth(next).unwrap()
        } else {
            let Some(g) = &state.geometry else {
                return false;
            };
            let Some(column) = g.column(state.columns[col].id) else {
                return false;
            };
            let resolved = |ratio| {
                proportional_width(
                    g.tiling.size.width,
                    g.gaps.inner.horizontal,
                    clamp_ratio(ratio, &self.settings),
                )
            };
            // One logical pixel of allowance, separate from semantic ratio matching.
            if backwards {
                presets
                    .clone()
                    .rev()
                    .find(|&r| resolved(r) + 1.0 < column.width)
                    .unwrap_or_else(|| presets.clone().next_back().unwrap())
            } else {
                presets.clone().find(|&r| column.width + 1.0 < resolved(r)).unwrap_or(first)
            }
        };
        if matches!(state.columns[col].width, ColumnWidth::Proportion(r) if r == target) {
            return false;
        }
        state.mutate_width(&self.settings, &self.inactive, anchor, |state| {
            state.columns[col].width = ColumnWidth::Proportion(target);
        });
        true
    }

    fn toggle_fullscreen(&mut self, layout: LayoutId, within_gaps: bool) -> Vec<WindowId> {
        let Some((state, col, row)) = Self::selected_mut(&mut self.layouts, layout, &self.inactive)
        else {
            return Vec::new();
        };
        let wid = state.columns[col].windows[row];
        let fullscreen = state.fullscreen.remove(&wid);
        let gaps = state.fullscreen_within_gaps.remove(&wid);
        let was_same = if within_gaps { gaps } else { fullscreen };
        if was_same {
            state.restore_fullscreen_view();
        } else {
            if state.fullscreen_restore.is_none() {
                state.fullscreen_restore = state.bookmark();
            }
            if within_gaps {
                state.fullscreen_within_gaps.insert(wid);
            } else {
                state.fullscreen.insert(wid);
            }
            if let Some(column) = state
                .geometry
                .as_ref()
                .and_then(|g| state.columns.get(state.active_column).and_then(|c| g.column(c.id)))
            {
                state.viewport.set_target(column.world_x);
            }
        }
        vec![wid]
    }
}

impl LayoutSystem for ScrollingLayoutSystem {
    fn window_participates(&self, window: WindowId) -> bool { !self.inactive.contains(&window) }

    fn set_window_participation(&mut self, window: WindowId, participates: bool) -> bool {
        let changed = if participates {
            self.inactive.remove(&window)
        } else {
            self.inactive.insert(window)
        };
        if !changed {
            return false;
        }
        for state in self.layouts.values_mut().filter(|state| state.locate(window).is_some()) {
            let fallback = state.mutate(&self.settings, &self.inactive, |state| {
                if state.selected(&self.inactive).is_some() {
                    return None;
                }
                state.select_available_column(
                    state.transient_restore.as_ref().map(|bookmark| bookmark.column),
                    &self.inactive,
                )
            });
            if let Some(column) = fallback {
                let restored = state
                    .transient_restore
                    .take()
                    .filter(|bookmark| bookmark.column == column)
                    .is_some_and(|bookmark| state.restore(bookmark));
                if !restored {
                    state.reveal(&self.settings);
                }
            }
        }
        true
    }

    fn create_layout(&mut self) -> LayoutId { self.layouts.insert(LayoutState::default()) }

    fn contains_layout(&self, layout: LayoutId) -> bool { self.layouts.contains_key(layout) }

    fn clone_layout(&mut self, layout: LayoutId) -> LayoutId {
        let mut state = self.layouts.get(layout).cloned().unwrap_or_default();
        if let Viewport::Pending { target, .. } = state.viewport {
            state.viewport = Viewport::Static(target);
        } else if matches!(state.viewport, Viewport::Animation(_)) {
            let offset = state.viewport.offset();
            state.viewport = Viewport::Static(
                state.camera_bounds().map_or(offset, |(min, max)| offset.clamp(min, max)),
            );
        }
        self.layouts.insert(state)
    }

    fn remove_layout(&mut self, layout: LayoutId) { self.layouts.remove(layout); }

    fn draw_tree(&self, layout: LayoutId) -> String {
        let Some(state) = self.layouts.get(layout) else {
            return String::new();
        };
        state
            .columns
            .iter()
            .enumerate()
            .map(|(index, col)| {
                format!(
                    "Column {index}: {:?} active={}\n",
                    col.windows, col.active_window
                )
            })
            .collect()
    }

    fn container_tree(&self, layout: LayoutId) -> wm_protocol::ContainerTreeNode {
        let state = self.layouts.get(layout).expect("unknown scrolling layout");
        let children = state
            .columns
            .iter()
            .map(|column| {
                let windows = column
                    .windows
                    .iter()
                    .enumerate()
                    .map(|(index, &window)| wm_protocol::ContainerTreeNode {
                        node_id: (((window.pid as u32 as u64) << 32) | u64::from(window.idx.get()))
                            .rotate_left(1)
                            | 1,
                        node_type: wm_protocol::ContainerNodeType::Window,
                        weight: Some(column.height_weights.get(index).copied().unwrap_or(1.0)),
                        window_id: Some(window.into()),
                        is_selected: state.selected(&self.inactive) == Some(window),
                        is_fullscreen: state.fullscreen.contains(&window),
                        is_fullscreen_within_gaps: state.fullscreen_within_gaps.contains(&window),
                        ..Default::default()
                    })
                    .collect();
                wm_protocol::ContainerTreeNode {
                    node_id: column.id.0,
                    layout_kind: Some(wm_protocol::LayoutKind::Vertical),
                    role: Some("column".to_owned()),
                    children: windows,
                    ..Default::default()
                }
            })
            .collect();

        wm_protocol::ContainerTreeNode {
            layout_kind: Some(wm_protocol::LayoutKind::Horizontal),
            children,
            ..Default::default()
        }
    }

    /// Environmental changes are explicit mutations, never side effects of frame reads.
    fn prepare_layout(
        &mut self,
        layout: LayoutId,
        screen: CGRect,
        constraints: &HashMap<WindowId, WindowLayoutConstraints>,
        gaps: &GapSettings,
    ) {
        let Some(state) = self.layouts.get_mut(layout) else {
            return;
        };
        state.prepare_geometry(&self.settings, &self.inactive, screen, constraints, gaps);
    }

    fn calculate_layout(
        &self,
        layout: LayoutId,
        screen: CGRect,
        _stack_offset: f64,
        constraints: &HashMap<WindowId, WindowLayoutConstraints>,
        gaps: &GapSettings,
        _stack_line: crate::common::config::StackLineReserve,
    ) -> Vec<(WindowId, CGRect)> {
        self.calculate_frames(layout, screen, constraints, gaps, true)
    }

    fn selected_window(&self, layout: LayoutId) -> Option<WindowId> {
        self.layouts.get(layout)?.selected(&self.inactive)
    }

    fn all_windows_in_layout(&self, layout: LayoutId) -> Vec<WindowId> {
        self.layouts.get(layout).map(LayoutState::all_windows).unwrap_or_default()
    }

    fn window_slot(&self, layout: LayoutId, window: WindowId) -> Option<Vec<usize>> {
        let (col, row) = self.layouts.get(layout)?.locate(window)?;
        Some(vec![col, row])
    }

    fn visible_windows_in_layout(&self, layout: LayoutId) -> Vec<WindowId> {
        self.all_windows_in_layout(layout)
            .into_iter()
            .filter(|w| self.window_participates(*w))
            .collect()
    }

    fn visible_windows_under_selection(&self, layout: LayoutId) -> Vec<WindowId> {
        self.layouts
            .get(layout)
            .and_then(|s| s.columns.get(s.available_column(&self.inactive)?))
            .map(|c| c.windows.iter().copied().filter(|w| self.window_participates(*w)).collect())
            .unwrap_or_default()
    }

    fn ascend_selection(&mut self, layout: LayoutId) -> bool {
        self.move_focus(layout, Direction::Up).0.is_some()
    }

    fn descend_selection(&mut self, layout: LayoutId) -> bool {
        self.move_focus(layout, Direction::Down).0.is_some()
    }

    fn move_focus(
        &mut self,
        layout: LayoutId,
        direction: Direction,
    ) -> (Option<WindowId>, Vec<WindowId>) {
        let Some(wid) = self.window_in_direction(layout, direction) else {
            return (None, Vec::new());
        };
        self.select_window(layout, wid);
        (Some(wid), self.visible_windows_under_selection(layout))
    }

    fn window_in_direction(&self, layout: LayoutId, direction: Direction) -> Option<WindowId> {
        let state = self.layouts.get(layout)?;
        let (col, row) = state.selected_location(&self.inactive)?;
        let selected = |column: &Column| {
            column
                .selected()
                .filter(|w| !self.inactive.contains(w))
                .or_else(|| column.windows.iter().copied().find(|w| !self.inactive.contains(w)))
        };
        match direction {
            Direction::Left => state.columns[..col].iter().rev().find_map(selected),
            Direction::Right => state.columns[col + 1..].iter().find_map(selected),
            Direction::Up => state.columns[col].windows[..row]
                .iter()
                .rev()
                .copied()
                .find(|w| !self.inactive.contains(w)),
            Direction::Down => state.columns[col].windows[row + 1..]
                .iter()
                .copied()
                .find(|w| !self.inactive.contains(w)),
        }
    }

    fn add_window_after_selection(&mut self, layout: LayoutId, wid: WindowId) {
        self.insert(layout, wid);
    }

    fn replace_window(&mut self, from: WindowId, to: WindowId) {
        if self.inactive.remove(&from) {
            self.inactive.insert(to);
        }
        for state in self.layouts.values_mut() {
            state.mutate(&self.settings, &self.inactive, |state| {
                for column in &mut state.columns {
                    for window in &mut column.windows {
                        if *window == from {
                            *window = to;
                        }
                    }
                }
                if state.fullscreen.remove(&from) {
                    state.fullscreen.insert(to);
                }
                if state.fullscreen_within_gaps.remove(&from) {
                    state.fullscreen_within_gaps.insert(to);
                }
            });
        }
    }

    fn remove_window(&mut self, wid: WindowId) {
        self.inactive.remove(&wid);
        for state in self.layouts.values_mut() {
            Self::remove_from_state(state, &self.settings, wid, &self.inactive);
        }
    }

    fn remove_windows_for_app(&mut self, pid: pid_t) {
        self.inactive.retain(|w| w.pid != pid);
        for state in self.layouts.values_mut() {
            for wid in state.all_windows().into_iter().filter(|w| w.pid == pid) {
                Self::remove_from_state(state, &self.settings, wid, &self.inactive);
            }
        }
    }

    fn set_windows_for_app(&mut self, layout: LayoutId, pid: pid_t, desired: Vec<WindowId>) {
        let current = self.windows_for_app(layout, pid);
        let delta =
            reconcile_app_membership(pid, current, desired, |w| self.window_participates(w));
        if let Some(state) = self.layouts.get_mut(layout) {
            for wid in delta.removals {
                Self::remove_from_state(state, &self.settings, wid, &self.inactive);
            }
        }
        for wid in delta.additions {
            self.insert(layout, wid);
        }
    }

    fn contains_window(&self, layout: LayoutId, wid: WindowId) -> bool {
        self.layouts.get(layout).is_some_and(|state| state.locate(wid).is_some())
    }

    fn select_window(&mut self, layout: LayoutId, wid: WindowId) -> bool {
        if !self.window_participates(wid) {
            return false;
        }
        let Some(state) = self.layouts.get_mut(layout) else {
            return false;
        };
        if !state.awaiting_active_column && state.selected(&self.inactive) == Some(wid) {
            return true;
        }
        if !state.activate(wid) {
            return false;
        }
        state.transient_restore = None;
        if state
            .fullscreen_restore
            .as_ref()
            .is_some_and(|b| b.column != state.columns[state.active_column].id)
        {
            state.fullscreen_restore = None;
        }
        state.reveal(&self.settings);
        true
    }

    fn on_window_resized(
        &mut self,
        layout: LayoutId,
        wid: WindowId,
        old_frame: CGRect,
        new_frame: CGRect,
        screen: CGRect,
        gaps: &GapSettings,
    ) {
        if !self.window_participates(wid) {
            return;
        }
        let Some(state) = self.layouts.get_mut(layout) else {
            return;
        };
        let Some((col, row)) = state.locate(wid) else {
            return;
        };
        let width_changed = (new_frame.size.width - old_frame.size.width).abs() > 0.5;
        let height_changed = (new_frame.size.height - old_frame.size.height).abs() > 0.5;
        if !width_changed && !height_changed {
            return;
        }
        let tiling = compute_tiling_area(screen, gaps);
        state.mutate(&self.settings, &self.inactive, |state| {
            // Display moves can resize only the height. Keep the requested width
            // (including preserved pixel widths) unless the width actually changed.
            if width_changed {
                state.columns[col].width = ColumnWidth::Proportion(clamp_ratio(
                    width_ratio(tiling.size.width, gaps.inner.horizontal, new_frame.size.width),
                    &self.settings,
                ));
            }
            let column = &mut state.columns[col];
            let active_rows = column.windows.iter().filter(|w| !self.inactive.contains(*w)).count();
            if height_changed && active_rows > 1 {
                let total = (tiling.size.height
                    - gaps.inner.vertical * active_rows.saturating_sub(1) as f64)
                    .max(1.0);
                set_height_share(
                    column,
                    row,
                    (new_frame.size.height / total).clamp(0.05, 0.95),
                    total,
                    &self.inactive,
                );
            }
        });
    }

    fn swap_windows(&mut self, layout: LayoutId, a: WindowId, b: WindowId) -> bool {
        if !self.window_participates(a) || !self.window_participates(b) {
            return false;
        }
        let Some(state) = self.layouts.get_mut(layout) else {
            return false;
        };
        let (Some((ac, ar)), Some((bc, br))) = (state.locate(a), state.locate(b)) else {
            return false;
        };
        state.mutate(&self.settings, &self.inactive, |state| {
            let selected = state.selected(&self.inactive);
            let aw = state.columns[ac].height_weights[ar];
            let bw = state.columns[bc].height_weights[br];
            state.columns[ac].windows[ar] = b;
            state.columns[bc].windows[br] = a;
            state.columns[ac].height_weights[ar] = bw;
            state.columns[bc].height_weights[br] = aw;
            if let Some(wid) = selected {
                state.activate(wid);
            }
        });
        true
    }

    fn apply_target_drop(
        &mut self,
        layout: LayoutId,
        source: WindowId,
        target: WindowId,
        action: WindowDropAction,
    ) -> bool {
        if !self.window_participates(source) || !self.window_participates(target) {
            return false;
        }
        if let WindowDropAction::Move(direction) = action {
            return self.select_window(layout, source) && self.move_selection(layout, direction);
        }
        let Some(state) = self.layouts.get_mut(layout) else {
            return false;
        };
        let viewport = (state.selected(&self.inactive) == Some(source))
            .then(|| (state.viewport.clone(), state.rebase));
        let changed = if action == WindowDropAction::Swap {
            self.swap_windows(layout, source, target)
        } else {
            state.transient_restore = None;
            state.mutate(&self.settings, &self.inactive, |state| {
                state.transfer(source, target, action, &self.inactive)
            })
        };
        if changed && let Some((viewport, rebase)) = viewport {
            // Keep the viewport fixed while the tile moves to its drop destination.
            let state = &mut self.layouts[layout];
            state.viewport = viewport;
            state.rebase = rebase;
            state.reconcile_camera_bounds();
            state.reveal(&self.settings);
        }
        changed
    }

    fn reorder_column(
        &mut self,
        layout: LayoutId,
        request: &crate::layout_engine::ColumnReorderRequest,
    ) -> bool {
        let Some(state) = self.layouts.get_mut(layout) else {
            return false;
        };
        let Some(source) = state.columns.iter().position(|column| column.id == request.source)
        else {
            return false;
        };
        let Some(target) = state.columns.iter().position(|column| column.id == request.target)
        else {
            return false;
        };
        if source == target
            || state.columns[source].windows != request.source_members
            || state.columns[target].windows != request.target_members
            || !state.columns[source]
                .windows
                .iter()
                .any(|window| !self.inactive.contains(window))
            || !state.columns[target]
                .windows
                .iter()
                .any(|window| !self.inactive.contains(window))
        {
            return false;
        }
        let slot = target + usize::from(request.placement == ColumnPlacement::After);
        let destination = slot - usize::from(source < slot);
        if source == destination {
            return false;
        }
        let active = state.columns.get(state.active_column).map(|column| column.id);
        state.transient_restore = None;
        state.mutate(&self.settings, &self.inactive, |state| {
            let column = state.columns.remove(source);
            state.columns.insert(destination, column);
            if let Some(index) = state.columns.iter().position(|column| Some(column.id) == active) {
                state.active_column = index;
            }
        });
        true
    }

    fn move_selection(&mut self, layout: LayoutId, direction: Direction) -> bool {
        if self.selected_window(layout).is_none() {
            return false;
        }
        let Some(state) = self.layouts.get_mut(layout) else {
            return false;
        };
        state.transient_restore = None;
        let horizontal = matches!(direction, Direction::Left | Direction::Right);
        let viewport = horizontal.then(|| state.viewport.clone());
        let moved = state.mutate(&self.settings, &self.inactive, |state| {
            let Some((col, row)) = state.selected_location(&self.inactive) else {
                return false;
            };
            if horizontal && state.columns[col].windows.len() > 1 {
                let wid = state.selected(&self.inactive).unwrap();
                let (width, weight) = state.detach(wid, &self.inactive).unwrap();
                state.new_column(
                    col + usize::from(direction == Direction::Right),
                    wid,
                    width,
                    weight,
                );
                return true;
            }
            let (index, len) = if horizontal {
                (col, state.columns.len())
            } else {
                (row, state.columns[col].windows.len())
            };
            let participates = |candidate: &usize| {
                if horizontal {
                    state.columns[*candidate].windows.iter().any(|w| !self.inactive.contains(w))
                } else {
                    !self.inactive.contains(&state.columns[col].windows[*candidate])
                }
            };
            let target = match direction {
                Direction::Left | Direction::Up => (0..index).rev().find(participates),
                Direction::Right | Direction::Down => (index + 1..len).find(participates),
            };
            let Some(target) = target else {
                return false;
            };
            if horizontal {
                state.columns.swap(col, target);
                state.active_column = target;
            } else {
                let column = &mut state.columns[col];
                column.windows.swap(row, target);
                column.height_weights.swap(row, target);
                column.active_window = target;
            }
            true
        });
        if let Some(viewport) = viewport {
            state.viewport = viewport;
            state.reconcile_camera_bounds();
            if moved {
                state.reveal(&self.settings);
            }
        }
        moved
    }

    fn move_selection_to_layout_after_selection(&mut self, from: LayoutId, to: LayoutId) {
        if from == to || !self.layouts.contains_key(to) {
            return;
        }
        let Some(wid) = self.selected_window(from) else {
            return;
        };
        let fullscreen = self.layouts[from].fullscreen.remove(&wid);
        let within_gaps = self.layouts[from].fullscreen_within_gaps.remove(&wid);
        self.layouts[from].transient_restore = None;
        let fullscreen_restore = self.layouts[from].fullscreen_restore.clone();
        let (width, weight) = self.layouts[from]
            .mutate(&self.settings, &self.inactive, |s| s.detach(wid, &self.inactive))
            .unwrap();
        if !self.layouts[from].restore_fullscreen_view() {
            self.layouts[from].reveal(&self.settings);
        }
        self.layouts[to].mutate(&self.settings, &self.inactive, |s| {
            let index = s.selected_location(&self.inactive).map_or(0, |(col, _)| col + 1);
            s.new_column(index, wid, width, weight);
            if fullscreen {
                s.fullscreen.insert(wid);
            }
            if within_gaps {
                s.fullscreen_within_gaps.insert(wid);
            }
            s.fullscreen_restore =
                fullscreen_restore.filter(|_| fullscreen || within_gaps).map(|bookmark| {
                    ViewBookmark {
                        column: s.columns[s.active_column].id,
                        relative_offset: bookmark.relative_offset,
                    }
                });
        });
        self.layouts[to].reveal(&self.settings);
    }

    fn toggle_fullscreen_of_selection(&mut self, layout: LayoutId) -> Vec<WindowId> {
        self.toggle_fullscreen(layout, false)
    }

    fn toggle_fullscreen_within_gaps_of_selection(&mut self, layout: LayoutId) -> Vec<WindowId> {
        self.toggle_fullscreen(layout, true)
    }

    fn has_any_fullscreen_node(&self, layout: LayoutId) -> bool {
        self.layouts.get(layout).is_some_and(|s| {
            s.fullscreen
                .iter()
                .chain(s.fullscreen_within_gaps.iter())
                .any(|w| !self.inactive.contains(w))
        })
    }

    fn join_selection_with_direction(&mut self, layout: LayoutId, direction: Direction) {
        if !matches!(direction, Direction::Left | Direction::Right) {
            return;
        }
        let Some(target) = self.window_in_direction(layout, direction) else {
            return;
        };
        let Some(source) = self.selected_window(layout) else {
            return;
        };
        self.apply_target_drop(layout, source, target, WindowDropAction::Stack);
    }

    fn consume_or_expel_selection(&mut self, layout: LayoutId, direction: Direction) {
        if !matches!(direction, Direction::Left | Direction::Right) {
            return;
        }
        if self.parent_of_selection_is_stacked(layout) {
            self.move_selection(layout, direction);
        } else {
            self.join_selection_with_direction(layout, direction);
        }
    }

    fn apply_stacking_to_parent_of_selection(
        &mut self,
        layout: LayoutId,
        _orientation: crate::common::config::StackDefaultOrientation,
    ) -> Vec<WindowId> {
        let Some((state, col, _)) = Self::selected_mut(&mut self.layouts, layout, &self.inactive)
        else {
            return Vec::new();
        };
        let participates = |index: &usize| {
            state.columns[*index]
                .windows
                .iter()
                .any(|window| !self.inactive.contains(window))
        };
        let Some(target) = (col + 1..state.columns.len())
            .find(participates)
            .or_else(|| (0..col).rev().find(participates))
        else {
            return Vec::new();
        };
        let moved = state.columns[target].windows.clone();
        let selected = state.selected(&self.inactive).unwrap();
        state.transient_restore = None;
        state.mutate(&self.settings, &self.inactive, |state| {
            let mut neighbor = state.columns.remove(target);
            let column = &mut state.columns[col - usize::from(target < col)];
            column.windows.append(&mut neighbor.windows);
            column.height_weights.append(&mut neighbor.height_weights);
            state.activate(selected);
        });
        moved.into_iter().filter(|window| !self.inactive.contains(window)).collect()
    }

    fn unstack_parent_of_selection(
        &mut self,
        layout: LayoutId,
        _orientation: crate::common::config::StackDefaultOrientation,
    ) -> Vec<WindowId> {
        let Some((state, col, _)) = Self::selected_mut(&mut self.layouts, layout, &self.inactive)
        else {
            return Vec::new();
        };
        let selected = state.selected(&self.inactive).unwrap();
        let moved: Vec<_> =
            state.columns[col].windows.iter().copied().filter(|w| *w != selected).collect();
        let raised = if moved.is_empty() {
            Vec::new()
        } else {
            state.columns[col]
                .windows
                .iter()
                .copied()
                .filter(|window| !self.inactive.contains(window))
                .collect()
        };
        state.transient_restore = None;
        state.mutate(&self.settings, &self.inactive, |state| {
            for (index, &wid) in moved.iter().enumerate() {
                let (width, weight) = state.detach(wid, &self.inactive).unwrap();
                state.new_column(col + 1 + index, wid, width, weight);
            }
            state.activate(selected);
        });
        raised
    }

    fn parent_of_selection_is_stacked(&self, layout: LayoutId) -> bool {
        self.layouts
            .get(layout)
            .and_then(|s| s.columns.get(s.available_column(&self.inactive)?))
            .is_some_and(|c| c.windows.len() > 1)
    }

    fn unjoin_selection(&mut self, layout: LayoutId) {
        if self.parent_of_selection_is_stacked(layout) {
            self.move_selection(layout, Direction::Right);
        }
    }

    fn resize_selection_by(
        &mut self,
        layout: LayoutId,
        amount: f64,
        orientation: ResizeOrientation,
        anchor: HorizontalResizeAnchor,
    ) {
        if !amount.is_finite() {
            return;
        }
        let Some((state, col, row)) = Self::selected_mut(&mut self.layouts, layout, &self.inactive)
        else {
            return;
        };
        let active_rows = state.columns[col]
            .windows
            .iter()
            .filter(|w| !self.inactive.contains(*w))
            .count();
        let vertical = orientation == ResizeOrientation::Vertical
            || (orientation == ResizeOrientation::Smart && active_rows > 1);
        if vertical {
            state.mutate(&self.settings, &self.inactive, |state| {
                let column = &mut state.columns[col];
                if active_rows > 1 {
                    let total: f64 = column
                        .windows
                        .iter()
                        .zip(&column.height_weights)
                        .filter(|(window, _)| !self.inactive.contains(*window))
                        .map(|(_, weight)| weight)
                        .sum();
                    let share = (column.height_weights[row] / total + amount).clamp(0.05, 0.95);
                    set_height_share(column, row, share, total.max(10_000.0), &self.inactive);
                }
            });
        } else {
            state.mutate_width(&self.settings, &self.inactive, anchor, |state| {
                let column = &mut state.columns[col];
                let ratio = state
                    .geometry
                    .as_ref()
                    .and_then(|g| {
                        g.column(column.id).map(|c| {
                            width_ratio(g.tiling.size.width, g.gaps.inner.horizontal, c.width)
                        })
                    })
                    .unwrap_or(match column.width {
                        ColumnWidth::Proportion(r) => r,
                        _ => self.settings.column_width_ratio,
                    });
                column.width = ColumnWidth::Proportion(clamp_ratio(ratio + amount, &self.settings));
            });
        }
    }
}

fn set_height_share(
    column: &mut Column,
    row: usize,
    share: f64,
    scale: f64,
    inactive: &HashSet<WindowId>,
) {
    let other: f64 = column
        .height_weights
        .iter()
        .zip(&column.windows)
        .enumerate()
        .filter(|(i, (_, window))| *i != row && !inactive.contains(*window))
        .map(|(_, (weight, _))| weight)
        .sum();
    let active_total = column.height_weights[row] + other;
    let active_rows = column.windows.iter().filter(|w| !inactive.contains(*w)).count();
    for (index, weight) in column.height_weights.iter_mut().enumerate() {
        *weight = if inactive.contains(&column.windows[index]) {
            *weight * scale / active_total
        } else if index == row {
            share * scale
        } else if other > 0.0 {
            (1.0 - share) * scale * *weight / other
        } else {
            (1.0 - share) * scale / active_rows.saturating_sub(1).max(1) as f64
        };
    }
}
#[cfg(test)]
pub(crate) mod tests {
    use crate::common::config::ScrollingFocusNavigationStyle;
    pub(crate) fn presented_frames(
        system: &super::ScrollingLayoutSystem,
        layout: crate::layout_engine::LayoutId,
    ) -> std::vec::IntoIter<(crate::actor::app::WindowId, objc2_core_foundation::CGRect)> {
        system
            .presentation(layout)
            .map(|(camera, frames)| {
                frames
                    .into_iter()
                    .map(|(wid, frame, fixed)| {
                        (wid, camera.frame_at_offset(frame, fixed, 1.0, camera.offset()))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
            .into_iter()
    }
    use super::*;
    use crate::common::config::{ScrollingWidthOverride, StackDefaultOrientation};

    fn wid(index: u32) -> WindowId { WindowId::new(1, index) }

    struct Fixture {
        system: ScrollingLayoutSystem,
        layout: LayoutId,
        screen: CGRect,
        gaps: GapSettings,
        constraints: HashMap<WindowId, WindowLayoutConstraints>,
    }

    impl Fixture {
        fn new(count: u32) -> Self {
            let settings = ScrollingLayoutSettings {
                column_width_ratio: 0.5,
                min_column_width_ratio: 0.1,
                alignment: ScrollingAlignment::Left,
                preserve_window_sizes: false,
                ..Default::default()
            };
            let mut system = ScrollingLayoutSystem::new(&settings);
            let layout = system.create_layout();
            for index in 1..=count {
                system.add_window_after_selection(layout, wid(index));
            }
            if count > 0 {
                system.select_window(layout, wid(1));
            }
            let mut fixture = Self {
                system,
                layout,
                screen: CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1000.0, 800.0)),
                gaps: GapSettings::default(),
                constraints: HashMap::default(),
            };
            fixture.prepare();
            fixture
        }

        fn prepare(&mut self) {
            self.system
                .prepare_layout(self.layout, self.screen, &self.constraints, &self.gaps);
        }

        fn frames(&mut self) -> Vec<(WindowId, CGRect)> {
            self.prepare();
            self.system.calculate_frames(
                self.layout,
                self.screen,
                &self.constraints,
                &self.gaps,
                false,
            )
        }

        fn frame(&mut self, index: u32) -> CGRect {
            self.frames().into_iter().find(|(w, _)| *w == wid(index)).unwrap().1
        }

        fn select(&mut self, index: u32) {
            assert!(self.system.select_window(self.layout, wid(index)));
        }

        fn selected(&self) -> Option<WindowId> { self.system.selected_window(self.layout) }

        fn focus(&mut self, direction: Direction) -> Option<WindowId> {
            self.system.move_focus(self.layout, direction).0
        }

        fn drop(&mut self, source: u32, target: u32, action: WindowDropAction) {
            assert!(self.system.apply_window_drop(self.layout, wid(source), wid(target), action));
        }
    }

    #[test]
    fn axis_constraints_mixed_bounds_keep_stacked_rows_within_screen() {
        let mut f = Fixture::new(3);
        f.screen.size.height = 1000.0;
        f.drop(2, 1, WindowDropAction::Stack);
        f.drop(3, 2, WindowDropAction::Stack);
        for (index, min_height, max_height) in [(1, 600.0, 0.0), (2, 0.0, 600.0), (3, 200.0, 0.0)] {
            f.constraints.insert(wid(index), WindowLayoutConstraints {
                is_resizable: true,
                min_height,
                max_height,
                ..Default::default()
            });
        }
        f.system.layouts[f.layout].columns[0].height_weights = vec![1.0, 9.0, 1.0];
        f.system.layouts[f.layout].geometry = None;
        let frames = f.frames();
        assert_eq!(frames.len(), 3);
        for ((window, frame), (index, y, height)) in
            frames.into_iter().zip([(1, 0.0, 600.0), (2, 600.0, 200.0), (3, 800.0, 200.0)])
        {
            assert_eq!(window, wid(index));
            assert!((frame.origin.y - y).abs() < 0.001, "row {index}: {frame:?}");
            assert!(
                (frame.size.height - height).abs() < 0.001,
                "row {index}: {frame:?}"
            );
        }
    }

    fn column_request(
        f: &Fixture,
        source: usize,
        target: usize,
        placement: ColumnPlacement,
    ) -> crate::layout_engine::ColumnReorderRequest {
        let columns = &f.system.layouts[f.layout].columns;
        crate::layout_engine::ColumnReorderRequest {
            space: crate::sys::screen::SpaceId::new(1),
            workspace: <crate::layout_engine::VirtualWorkspaceId as slotmap::Key>::null(),
            source: columns[source].id,
            target: columns[target].id,
            placement,
            source_members: columns[source].windows.clone(),
            target_members: columns[target].windows.clone(),
        }
    }

    fn column_members(f: &Fixture) -> Vec<Vec<WindowId>> {
        f.system.layouts[f.layout]
            .columns
            .iter()
            .map(|column| column.windows.clone())
            .collect()
    }

    #[test]
    fn column_reorder_moves_first_middle_and_last_before_and_after() {
        for (source, target, placement, expected) in [
            (0, 2, ColumnPlacement::Before, vec![2, 1, 3, 4]),
            (0, 2, ColumnPlacement::After, vec![2, 3, 1, 4]),
            (3, 1, ColumnPlacement::Before, vec![1, 4, 2, 3]),
            (3, 1, ColumnPlacement::After, vec![1, 2, 4, 3]),
            (1, 3, ColumnPlacement::After, vec![1, 3, 4, 2]),
            (2, 0, ColumnPlacement::Before, vec![3, 1, 2, 4]),
        ] {
            let mut f = Fixture::new(4);
            let request = column_request(&f, source, target, placement);
            assert!(f.system.reorder_column(f.layout, &request));
            assert_eq!(
                column_members(&f),
                expected.into_iter().map(|n| vec![wid(n)]).collect::<Vec<_>>()
            );
            assert_eq!(f.selected(), Some(wid(1)));
        }
    }

    #[test]
    fn column_reorder_preserves_all_rows_ids_sizes_active_rows_and_camera_anchor() {
        let mut f = Fixture::new(6);
        f.drop(2, 1, WindowDropAction::Stack);
        f.select(2);
        f.system.resize_selection_by(
            f.layout,
            0.25,
            ResizeOrientation::Vertical,
            HorizontalResizeAnchor::Left,
        );
        f.system.resize_selection_by(
            f.layout,
            0.1,
            ResizeOrientation::Horizontal,
            HorizontalResizeAnchor::Left,
        );
        f.select(4);
        let before_frame = f.frame(4);
        let before: Vec<_> = f.system.layouts[f.layout]
            .columns
            .iter()
            .map(|column| {
                (
                    column.id,
                    column.windows.clone(),
                    column.active_window,
                    column.width,
                    column.height_weights.clone(),
                )
            })
            .collect();
        let request = column_request(&f, 0, 3, ColumnPlacement::After);
        assert!(f.system.reorder_column(f.layout, &request));
        assert_eq!(column_members(&f), vec![
            vec![wid(3)],
            vec![wid(4)],
            vec![wid(5)],
            vec![wid(1), wid(2)],
            vec![wid(6)]
        ]);
        for column in &f.system.layouts[f.layout].columns {
            let old = before.iter().find(|old| old.0 == column.id).unwrap();
            assert_eq!(column.windows, old.1);
            assert_eq!(column.active_window, old.2);
            assert_eq!(column.width, old.3);
            assert_eq!(column.height_weights, old.4);
        }
        assert_eq!(f.selected(), Some(wid(4)));
        assert_eq!(f.frame(4), before_frame);
    }

    #[test]
    fn column_reorder_rejects_noops_missing_stale_and_inactive_columns() {
        let mut f = Fixture::new(4);
        for (source, target, placement) in [
            (0, 0, ColumnPlacement::After),
            (0, 1, ColumnPlacement::Before),
            (2, 1, ColumnPlacement::After),
        ] {
            let request = column_request(&f, source, target, placement);
            assert!(!f.system.reorder_column(f.layout, &request));
        }
        let before = column_members(&f);
        let mut request = column_request(&f, 0, 3, ColumnPlacement::After);
        request.source = ColumnId(u64::MAX);
        assert!(!f.system.reorder_column(f.layout, &request));
        let mut request = column_request(&f, 0, 3, ColumnPlacement::After);
        request.target_members.push(wid(99));
        assert!(!f.system.reorder_column(f.layout, &request));
        let request = column_request(&f, 0, 3, ColumnPlacement::After);
        f.system.set_window_participation(wid(1), false);
        assert!(!f.system.reorder_column(f.layout, &request));
        assert_eq!(column_members(&f), before);
        f.system.set_window_participation(wid(1), true);
        let request = column_request(&f, 0, 3, ColumnPlacement::After);
        f.system.set_window_participation(wid(4), false);
        assert!(!f.system.reorder_column(f.layout, &request));
        f.system.set_window_participation(wid(4), true);
        let request = column_request(&f, 0, 3, ColumnPlacement::After);
        f.drop(2, 1, WindowDropAction::Stack);
        assert!(!f.system.reorder_column(f.layout, &request));
    }

    #[test]
    fn column_reorder_preserves_suspended_rows_with_full_membership_witnesses() {
        let mut f = Fixture::new(4);
        f.drop(2, 1, WindowDropAction::Stack);
        f.system.set_window_participation(wid(2), false);
        let request = column_request(&f, 0, 2, ColumnPlacement::After);
        assert!(f.system.reorder_column(f.layout, &request));
        assert_eq!(column_members(&f), vec![vec![wid(3)], vec![wid(4)], vec![
            wid(1),
            wid(2)
        ]]);
        assert!(!f.system.window_participates(wid(2)));
    }

    #[test]
    fn removing_selected_column_reveals_the_previous_available_column() {
        let mut f = Fixture::new(4);
        f.system.update_width_settings((1.0, 0.1, 1.0));
        f.select(4);
        f.system.set_window_participation(wid(3), false);
        f.system.remove_window(wid(4));

        assert_eq!(f.selected(), Some(wid(2)));
        assert_eq!(f.frame(2).origin.x, f.screen.origin.x);
    }

    #[test]
    fn suspended_rows_and_columns_preserve_sizes_and_geometry_navigation_indices() {
        let mut f = Fixture::new(3);
        f.drop(2, 1, WindowDropAction::Stack);
        f.select(1);
        f.system.resize_selection_by(
            f.layout,
            0.25,
            ResizeOrientation::Vertical,
            HorizontalResizeAnchor::Left,
        );
        let first = f.frame(1);
        let second = f.frame(2);
        let slot = f.system.window_slot(f.layout, wid(2));
        let ids: Vec<_> = f.system.layouts[f.layout].columns.iter().map(|c| c.id).collect();
        f.system.set_window_participation(wid(2), false);
        assert_eq!(f.frame(1).size.height, 800.0);
        assert_ne!(f.focus(Direction::Down), Some(wid(2)));
        assert!(
            !f.system.move_selection(f.layout, Direction::Down),
            "keyboard reorder cannot swap a suspended row"
        );
        assert_eq!(f.system.window_slot(f.layout, wid(2)), slot);
        f.select(3);
        let before_x = f.frame(3).origin.x;
        f.system.set_window_participation(wid(1), false);
        assert_eq!(
            f.frame(3).origin.x,
            before_x,
            "keep the surviving column anchored"
        );
        assert_eq!(f.system.snap_to_nearest_column(f.layout), Some(wid(3)));
        assert_eq!(
            f.selected(),
            Some(wid(3)),
            "geometry index zero is canonical column one"
        );
        assert_eq!(f.focus(Direction::Left), None);
        f.system.set_window_participation(wid(2), true);
        f.system.set_window_participation(wid(1), true);
        assert_eq!(f.frame(1).size, first.size);
        assert_eq!(f.frame(2).size, second.size);
        assert_eq!(f.system.window_slot(f.layout, wid(2)), slot);
        assert_eq!(
            f.system.layouts[f.layout].columns.iter().map(|c| c.id).collect::<Vec<_>>(),
            ids
        );
    }

    #[test]
    fn unarranged_frame_queries_reveal_selection_without_moving_on_activation() {
        let mut f = Fixture::new(0);
        f.layout = f.system.create_layout();
        for index in 1..=4 {
            f.system.add_window_after_selection(f.layout, wid(index));
        }
        let query = |f: &Fixture| {
            f.system.calculate_frames(f.layout, f.screen, &f.constraints, &f.gaps, false)
        };
        let before = query(&f);
        let selected = before.iter().find(|(w, _)| *w == wid(4)).unwrap().1;
        assert!(selected.origin.x >= 0.0 && selected.max().x <= 1000.0);
        assert_eq!(query(&f), before);
        f.prepare();
        assert_eq!(query(&f), before);

        let wider = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1400.0, 800.0));
        f.screen = wider;
        let resized = query(&f);
        f.prepare();
        assert_eq!(query(&f), resized);
    }

    #[test]
    fn width_anchor_preserves_fullscreen_restore_and_expanded_single_column() {
        for within_gaps in [false, true] {
            let mut restored_frames = Vec::new();
            for anchor in [HorizontalResizeAnchor::Left, HorizontalResizeAnchor::Right] {
                let mut f = Fixture::new(3);
                f.select(2);
                f.system.center_selected_column(f.layout);
                f.system.toggle_fullscreen(f.layout, within_gaps);
                f.system.switch_preset_column_width(f.layout, false, anchor);
                f.system
                    .resize_selection_by(f.layout, -0.1, ResizeOrientation::Horizontal, anchor);
                assert_eq!(f.frame(2), f.screen);
                f.system.toggle_fullscreen(f.layout, within_gaps);
                restored_frames.push(f.frames());
            }
            assert_eq!(restored_frames[0], restored_frames[1]);
        }
        let mut f = Fixture::new(1);
        f.system.settings.expand_single_column = true;
        f.system.layouts[f.layout].geometry = None;
        let before = f.frame(1);
        for _ in 0..3 {
            assert!(f.system.switch_preset_column_width(
                f.layout,
                false,
                HorizontalResizeAnchor::Right
            ));
            assert_eq!(f.frame(1), before);
        }
    }

    #[test]
    fn width_anchor_full_half_cycles_preserve_edges_and_column_order() {
        for (count, selected) in [(1, 1), (3, 1), (3, 2), (3, 3)] {
            for anchor in [HorizontalResizeAnchor::Left, HorizontalResizeAnchor::Right] {
                let mut f = Fixture::new(count);
                f.select(selected);
                f.system.settings.max_column_width_ratio = 1.0;
                f.system.settings.preset_column_widths = vec![1.0, 0.5];
                f.system
                    .resize_selection_by(f.layout, 0.5, ResizeOrientation::Horizontal, anchor);
                let members = column_members(&f);
                for _ in 0..3 {
                    assert!(f.system.switch_preset_column_width(f.layout, false, anchor));
                    let half = f.frame(selected);
                    assert_eq!(half.size.width, 500.0);
                    assert_eq!(
                        half.origin.x,
                        if anchor == HorizontalResizeAnchor::Right {
                            500.0
                        } else {
                            0.0
                        }
                    );
                    assert!(f.system.switch_preset_column_width(f.layout, false, anchor));
                    let full = f.frame(selected);
                    assert_eq!(full.origin.x, 0.0);
                    assert_eq!(full.size.width, 1000.0);
                    assert_eq!(f.selected(), Some(wid(selected)));
                    assert_eq!(column_members(&f), members);
                }
            }
        }
    }

    #[test]
    fn width_anchor_arbitrary_widths_keep_inset_edge_for_presets_and_steps() {
        for anchor in [HorizontalResizeAnchor::Left, HorizontalResizeAnchor::Right] {
            let mut f = Fixture::new(3);
            f.select(2);
            f.system
                .resize_selection_by(f.layout, 0.1, ResizeOrientation::Horizontal, anchor);
            f.system.center_selected_column(f.layout);
            let initial = f.frame(2);
            assert_eq!(initial.origin.x, 200.0);
            f.system.settings.preset_column_widths = vec![0.6, 0.4];
            for use_presets in [true, false] {
                for amount in [-0.2, 0.2] {
                    if use_presets {
                        assert!(f.system.switch_preset_column_width(f.layout, false, anchor));
                    } else {
                        f.system.resize_selection_by(
                            f.layout,
                            amount,
                            ResizeOrientation::Smart,
                            anchor,
                        );
                    }
                    let frame = f.frame(2);
                    assert_eq!(frame.size.width, if amount < 0.0 { 400.0 } else { 600.0 });
                    assert_eq!(
                        if anchor == HorizontalResizeAnchor::Right {
                            frame.max().x
                        } else {
                            frame.origin.x
                        },
                        if anchor == HorizontalResizeAnchor::Right {
                            initial.max().x
                        } else {
                            initial.origin.x
                        }
                    );
                }
            }
            assert_eq!(f.frame(2), initial);
        }
    }

    #[test]
    fn width_anchor_uses_constrained_width_and_keeps_vertical_stack_camera() {
        let mut f = Fixture::new(3);
        f.select(2);
        f.system.center_selected_column(f.layout);
        f.constraints.insert(wid(2), WindowLayoutConstraints {
            is_resizable: true,
            min_width: 300.0,
            max_width: 550.0,
            ..Default::default()
        });
        let right = f.frame(2).max().x;
        for (amount, width) in [(0.4, 550.0), (0.4, 550.0), (-0.8, 300.0), (-0.8, 300.0)] {
            f.system.resize_selection_by(
                f.layout,
                amount,
                ResizeOrientation::Horizontal,
                HorizontalResizeAnchor::Right,
            );
            let frame = f.frame(2);
            assert_eq!(frame.size.width, width);
            assert_eq!(frame.max().x, right);
        }
        f.system.settings.preset_column_widths = vec![0.8, 0.9];
        for _ in 0..2 {
            assert!(f.system.switch_preset_column_width(
                f.layout,
                false,
                HorizontalResizeAnchor::Right,
            ));
            assert_eq!(f.frame(2).max().x, right);
        }
        f.drop(3, 2, WindowDropAction::Stack);
        let x = f.frame(2).origin.x;
        for orientation in [ResizeOrientation::Vertical, ResizeOrientation::Smart] {
            f.system
                .resize_selection_by(f.layout, 0.1, orientation, HorizontalResizeAnchor::Right);
            assert_eq!(f.frame(2).origin.x, x);
            assert_eq!(f.frame(3).origin.x, x);
        }
    }

    #[test]
    fn width_anchor_obeys_asymmetric_gaps_display_origin_and_visibility() {
        let mut f = Fixture::new(3);
        f.screen.origin = CGPoint::new(-1500.0, 80.0);
        f.gaps.outer.left = 30.0;
        f.gaps.outer.right = 70.0;
        f.gaps.inner.horizontal = 20.0;
        f.system.settings.max_column_width_ratio = 1.0;
        f.prepare();
        f.system.resize_selection_by(
            f.layout,
            0.5,
            ResizeOrientation::Horizontal,
            HorizontalResizeAnchor::Right,
        );
        let right = f.frame(1).max().x;
        f.system.resize_selection_by(
            f.layout,
            -0.5,
            ResizeOrientation::Horizontal,
            HorizontalResizeAnchor::Right,
        );
        assert_eq!(f.frame(1).max().x, right);
        assert_eq!(right, -570.0);
        f.system.resize_selection_by(
            f.layout,
            0.5,
            ResizeOrientation::Horizontal,
            HorizontalResizeAnchor::Left,
        );
        assert_eq!(f.frame(1).origin.x, -1470.0);
        assert_eq!(f.frame(1).max().x, right);
        f.constraints.insert(wid(1), WindowLayoutConstraints {
            is_resizable: true,
            min_width: 1200.0,
            ..Default::default()
        });
        f.prepare();
        f.system.resize_selection_by(
            f.layout,
            -0.1,
            ResizeOrientation::Horizontal,
            HorizontalResizeAnchor::Right,
        );
        assert_eq!(f.frame(1).origin.x, -1470.0);
        assert_eq!(f.frame(1).size.width, 1200.0);
    }

    #[test]
    fn width_anchor_rapid_commands_use_destination_and_preserve_save_clone() {
        let mut f = Fixture::new(3);
        f.system.settings.max_column_width_ratio = 1.0;
        f.system.settings.preset_column_widths = vec![1.0, 0.5];
        for _ in 0..2 {
            assert!(f.system.switch_preset_column_width(
                f.layout,
                false,
                HorizontalResizeAnchor::Right,
            ));
        }
        let bounds = f.system.layouts[f.layout].geometry.as_ref().unwrap().bounds;
        let (mut presentation, _) = f.system.presentation(f.layout).unwrap();
        let now = Instant::now();
        presentation.retarget(0.0, 0.0, now, Duration::from_millis(300));
        presentation.sample(now + Duration::from_millis(30), 1.0);
        f.system.commit_presented_viewport(f.layout, &presentation.snapshot(now));
        let before = f.frame(1);
        assert!(before.origin.x > 0.0 && before.origin.x < 500.0);
        let cloned = f.system.clone_layout(f.layout);
        let frames = f.system.calculate_frames(cloned, f.screen, &f.constraints, &f.gaps, false);
        assert_eq!(frames.iter().find(|(w, _)| *w == wid(1)).unwrap().1, before);
        let snapshot = serde_json::to_string(&f.system).unwrap();
        let mut restored: ScrollingLayoutSystem = serde_json::from_str(&snapshot).unwrap();
        restored.update_settings(&f.system.settings);
        restored.prepare_layout(f.layout, f.screen, &f.constraints, &f.gaps);
        let frames = restored.calculate_frames(f.layout, f.screen, &f.constraints, &f.gaps, false);
        assert_eq!(frames.iter().find(|(w, _)| *w == wid(1)).unwrap().1, before);
        f.system.resize_selection_by(
            f.layout,
            -0.1,
            ResizeOrientation::Horizontal,
            HorizontalResizeAnchor::Right,
        );
        assert_eq!(f.frame(1).size.width, 400.0);
        assert_eq!(f.frame(1).max().x, 1000.0);
        f.system.resize_selection_by(
            f.layout,
            0.1,
            ResizeOrientation::Horizontal,
            HorizontalResizeAnchor::Right,
        );
        assert_eq!(f.frame(1).origin.x, 500.0);
        assert_eq!(
            f.system.layouts[f.layout].geometry.as_ref().unwrap().bounds,
            bounds
        );
        f.gaps.inner.vertical = 10.0;
        f.prepare();
        assert_eq!(f.frame(1).origin.x, 500.0);
    }

    #[test]
    fn right_anchored_width_survives_animation_reconciliation() {
        let mut f = Fixture::new(3);
        f.system.settings.max_column_width_ratio = 1.0;
        f.system.settings.preset_column_widths = vec![1.0, 0.5];
        for _ in 0..2 {
            assert!(f.system.switch_preset_column_width(
                f.layout,
                false,
                HorizontalResizeAnchor::Right,
            ));
        }
        assert_eq!(f.frame(1).origin.x, 500.0);
        let (mut presentation, _) = f.system.presentation(f.layout).unwrap();
        let now = Instant::now();
        presentation.retarget(0.0, 0.0, now, Duration::from_millis(300));
        f.system.commit_presented_viewport(f.layout, &presentation.snapshot(now));
        f.system.layouts[f.layout].reconcile_camera_bounds();
        let (mut presentation, _) = f.system.presentation(f.layout).unwrap();
        assert_eq!(presentation.target(), -500.0);
        presentation.finish();
        f.system.commit_presented_viewport(f.layout, &presentation.snapshot(now));
        assert_eq!(f.frame(1).origin.x, 500.0);
    }

    #[test]
    fn preset_width_cycles_and_effective_width_search() {
        for (width, backwards, expected) in [
            (
                ColumnWidth::Proportion(1.0 / 3.0),
                false,
                &[500.0, 667.0, 333.0][..],
            ),
            (ColumnWidth::Default, false, &[667.0][..]),
            (ColumnWidth::Proportion(0.25), false, &[333.0][..]),
            (ColumnWidth::Proportion(0.42), false, &[500.0][..]),
            (ColumnWidth::Proportion(0.60), false, &[667.0][..]),
            (ColumnWidth::Fixed(420.0), false, &[500.0][..]),
            (ColumnWidth::Fixed(800.0), false, &[333.0][..]),
            (ColumnWidth::Fixed(499.5), false, &[667.0][..]),
            (ColumnWidth::Fixed(498.9), false, &[500.0][..]),
            (
                ColumnWidth::Proportion(1.0 / 3.0),
                true,
                &[667.0, 500.0, 333.0][..],
            ),
            (ColumnWidth::Fixed(420.0), true, &[333.0][..]),
            (ColumnWidth::Fixed(200.0), true, &[667.0][..]),
        ] {
            let mut f = Fixture::new(1);
            f.system.layouts[f.layout].mutate(&f.system.settings, &f.system.inactive, |s| {
                s.columns[0].width = width
            });
            for &pixels in expected {
                assert!(f.system.switch_preset_column_width(
                    f.layout,
                    backwards,
                    HorizontalResizeAnchor::Left,
                ));
                assert_eq!(f.frame(1).size.width, pixels);
            }
        }
        let mut f = Fixture::new(1);
        f.system.settings.preset_column_widths = vec![0.7, f64::NAN, 0.3, 0.5, 0.0];
        for pixels in [700.0, 300.0, 500.0] {
            assert!(f.system.switch_preset_column_width(
                f.layout,
                false,
                HorizontalResizeAnchor::Left,
            ));
            assert_eq!(f.frame(1).size.width, pixels);
        }
        f.system.settings.preset_column_widths = vec![0.33333, 0.66667];
        for pixels in [667.0, 333.0, 667.0, 333.0] {
            assert!(f.system.switch_preset_column_width(
                f.layout,
                false,
                HorizontalResizeAnchor::Left,
            ));
            assert_eq!(f.frame(1).size.width, pixels);
        }
        f.system.settings.preset_column_widths = vec![-1.0, f64::INFINITY];
        assert!(!f.system.switch_preset_column_width(
            f.layout,
            false,
            HorizontalResizeAnchor::Left,
        ));
    }

    #[test]
    fn semantic_presets_advance_despite_constrained_geometry() {
        let mut f = Fixture::new(1);
        f.constraints.insert(wid(1), WindowLayoutConstraints {
            is_resizable: true,
            max_width: 450.0,
            ..Default::default()
        });
        f.system.resize_selection_by(
            f.layout,
            -0.08,
            ResizeOrientation::Horizontal,
            HorizontalResizeAnchor::Left,
        );
        f.prepare();
        for ratio in [0.5, 2.0 / 3.0] {
            assert!(f.system.switch_preset_column_width(
                f.layout,
                false,
                HorizontalResizeAnchor::Left,
            ));
            assert!(matches!(f.system.layouts[f.layout].columns[0].width,
                ColumnWidth::Proportion(r) if (r - ratio).abs() < 1e-6));
            assert_eq!(f.frame(1).size.width, 450.0);
        }
        for (start, target) in [(0.5000005, 2.0 / 3.0), (0.500002, 0.5)] {
            f.system.layouts[f.layout].mutate(&f.system.settings, &f.system.inactive, |s| {
                s.columns[0].width = ColumnWidth::Proportion(start);
            });
            assert!(f.system.switch_preset_column_width(
                f.layout,
                false,
                HorizontalResizeAnchor::Left,
            ));
            assert!(matches!(f.system.layouts[f.layout].columns[0].width,
                ColumnWidth::Proportion(r) if (r - target).abs() < 1e-6));
        }
    }

    #[test]
    fn preset_width_preserves_stack_selection_and_fullscreen_restore() {
        let mut f = Fixture::new(2);
        f.drop(2, 1, WindowDropAction::Stack);
        f.system.resize_selection_by(
            f.layout,
            0.1,
            ResizeOrientation::Vertical,
            HorizontalResizeAnchor::Left,
        );
        f.gaps.inner.horizontal = 20.0;
        let before = f.frames();
        let weights = f.system.layouts[f.layout].columns[0].height_weights.clone();
        for _ in 0..3 {
            assert!(f.system.switch_preset_column_width(
                f.layout,
                false,
                HorizontalResizeAnchor::Left,
            ));
        }
        assert_eq!(f.frames(), before); // Same membership, row heights and gap-aware half width.
        assert_eq!(f.frame(1).size.width, 490.0);
        assert_eq!(f.selected(), Some(wid(2)));
        assert_eq!(f.system.layouts[f.layout].columns[0].height_weights, weights);
        for within_gaps in [false, true] {
            f.system.toggle_fullscreen(f.layout, within_gaps);
            assert!(f.system.switch_preset_column_width(
                f.layout,
                false,
                HorizontalResizeAnchor::Left,
            ));
            assert_eq!(f.frame(2), f.screen);
            f.system.toggle_fullscreen(f.layout, within_gaps);
            assert_eq!(f.frame(2).size.width, 660.0);
            assert_eq!(f.selected(), Some(wid(2)));
            for _ in 0..2 {
                assert!(f.system.switch_preset_column_width(
                    f.layout,
                    false,
                    HorizontalResizeAnchor::Left,
                ));
            }
        }
        assert!(f.system.begin_viewport_gesture(f.layout, Instant::now()));
        assert!(
            f.system
                .switch_preset_column_width(f.layout, false, HorizontalResizeAnchor::Left,)
        );
        assert_eq!(f.selected(), Some(wid(2)));
        assert_eq!(
            f.system.update_viewport_gesture(f.layout, 10.0, Duration::ZERO),
            None
        );
    }

    #[test]
    fn single_column_expansion_restores_width_across_topology_and_settings_changes() {
        let mut f = Fixture::new(1);
        f.gaps.outer.left = 20.0;
        f.gaps.outer.right = 30.0;
        let mut settings = f.system.settings.clone();
        settings.expand_single_column = true;
        f.system.update_settings(&settings);
        assert_eq!(f.frame(1).size.width, 950.0);
        assert_eq!(f.frame(1).origin.x, 20.0);

        // A preset chosen while expanded survives the temporary geometry override.
        assert!(
            f.system
                .switch_preset_column_width(f.layout, false, HorizontalResizeAnchor::Left,)
        );
        assert_eq!(f.frame(1).size.width, 950.0);
        f.system.add_window_after_selection(f.layout, wid(2));
        assert_eq!(f.frame(1).size.width, 317.0);
        assert_eq!(f.frame(2).size.width, 475.0);

        // Multiple windows in one column still expand, retaining vertical layout.
        f.drop(2, 1, WindowDropAction::Stack);
        assert_eq!(f.frame(1).size, CGSize::new(950.0, 400.0));
        assert_eq!(f.frame(2).size, CGSize::new(950.0, 400.0));
        f.system.remove_window(wid(2));
        assert_eq!(f.frame(1).size, CGSize::new(950.0, 800.0));

        settings.expand_single_column = false;
        f.system.update_settings(&settings);
        assert_eq!(f.frame(1).size.width, 317.0);
    }

    #[test]
    fn single_column_expansion_respects_window_width_constraints() {
        for (constraints, width) in [
            (
                WindowLayoutConstraints {
                    is_resizable: true,
                    max_width: 600.0,
                    ..Default::default()
                },
                600.0,
            ),
            (
                WindowLayoutConstraints {
                    locked_width: 350.0,
                    ..Default::default()
                },
                350.0,
            ),
        ] {
            let mut f = Fixture::new(1);
            let mut settings = f.system.settings.clone();
            settings.expand_single_column = true;
            f.system.update_settings(&settings);
            f.constraints.insert(wid(1), constraints);
            assert_eq!(f.frame(1).size.width, width);
        }
    }

    #[test]
    fn half_width_single_column_and_visible_focus_do_not_expand_or_shift() {
        let mut f = Fixture::new(1);
        assert_eq!(f.frame(1).size.width, 500.0);
        f.system.add_window_after_selection(f.layout, wid(2));
        let before = f.frames();
        f.focus(Direction::Left);
        assert_eq!(f.frames(), before);
        f.focus(Direction::Right);
        assert_eq!(f.frames(), before);
        assert_eq!(f.frame(1).origin.x, 0.0);
        assert_eq!(f.frame(2).origin.x, 500.0);
    }

    #[test]
    fn half_width_columns_include_inner_gaps_in_their_share() {
        let mut f = Fixture::new(2);
        f.gaps.inner.horizontal = 20.0;
        let before = f.frames();
        assert_eq!(f.frame(1).size.width, 490.0);
        assert_eq!(f.frame(2).origin.x, 510.0);
        f.focus(Direction::Right);
        assert_eq!(f.frames(), before);
        f.focus(Direction::Left);
        assert_eq!(f.frames(), before);
    }

    #[test]
    fn unequal_and_clipped_columns_reveal_with_minimum_camera_motion() {
        let mut f = Fixture::new(3);
        f.select(2);
        f.system.resize_selection_by(
            f.layout,
            -0.1,
            ResizeOrientation::Horizontal,
            HorizontalResizeAnchor::Left,
        );
        let before = f.frames();
        f.select(1);
        f.select(2);
        assert_eq!(f.frames(), before);
        assert_eq!(f.frame(3).origin.x, 900.0);
        f.focus(Direction::Right);
        assert_eq!(f.frame(3).origin.x, 500.0);
        assert_eq!(f.frame(1).origin.x, -400.0);
        f.focus(Direction::Left);
        assert_eq!(f.frame(1).origin.x, -400.0);
        f.focus(Direction::Left);
        assert_eq!(f.frame(1).origin.x, 0.0);
    }

    #[test]
    fn columns_remember_independent_active_rows() {
        let mut f = Fixture::new(6);
        for (source, target) in [(2, 1), (4, 3), (5, 4)] {
            f.drop(source, target, WindowDropAction::Stack);
        }
        f.select(2);
        assert_eq!(f.focus(Direction::Right), Some(wid(5)));
        assert_eq!(f.focus(Direction::Right), Some(wid(6)));
        assert_eq!(f.focus(Direction::Left), Some(wid(5)));
        assert_eq!(f.focus(Direction::Up), Some(wid(4)));
        assert_eq!(f.focus(Direction::Left), Some(wid(2)));
        assert_eq!(f.focus(Direction::Right), Some(wid(4)));
        f.system.remove_window(wid(3));
        assert_eq!(f.selected(), Some(wid(4)));
        f.system.remove_window(wid(4));
        assert_eq!(f.selected(), Some(wid(5)));
    }

    #[test]
    fn horizontal_reorder_preserves_camera_and_vertical_reorder_preserves_stack() {
        let mut f = Fixture::new(3);
        f.select(2);
        f.frames();
        let offset = f.system.layouts[f.layout].viewport.start_offset();
        assert!(f.system.move_selection(f.layout, Direction::Right));
        assert_eq!(f.system.window_slot(f.layout, wid(2)), Some(vec![2, 0]));
        assert_eq!(f.system.window_slot(f.layout, wid(3)), Some(vec![1, 0]));
        assert_eq!(f.system.layouts[f.layout].viewport.start_offset(), offset);
        f.drop(2, 3, WindowDropAction::Stack);
        let before = f.frame(2);
        assert!(f.system.move_selection(f.layout, Direction::Up));
        assert_eq!(f.system.window_slot(f.layout, wid(2)), Some(vec![1, 0]));
        assert_eq!(f.frame(2).size, before.size);
        assert_eq!(f.selected(), Some(wid(2)));
    }

    #[test]
    fn insert_remove_and_preceding_resize_rebase_the_active_column() {
        let mut f = Fixture::new(4);
        f.select(3);
        let x = f.frame(3).origin.x;
        // Move an inactive window before the active one via the shared drop path.
        f.drop(4, 1, WindowDropAction::Insert(Direction::Left));
        assert_eq!(f.frame(3).origin.x, x);
        f.select(3);
        f.system.on_window_resized(
            f.layout,
            wid(4),
            CGRect::ZERO,
            CGRect::new(CGPoint::ZERO, CGSize::new(700.0, 800.0)),
            f.screen,
            &f.gaps,
        );
        assert_eq!(f.frame(3).origin.x, x);
        f.system.remove_window(wid(4));
        assert_eq!(f.frame(3).origin.x, x);
    }

    #[test]
    fn removing_a_transient_active_column_restores_the_previous_view() {
        let mut f = Fixture::new(3);
        f.select(2);
        f.system.center_selected_column(f.layout);
        let before = f.frames();
        f.system.add_window_after_selection(f.layout, wid(4));
        assert_eq!(f.selected(), Some(wid(4)));
        f.system.remove_window(wid(4));
        assert_eq!(f.selected(), Some(wid(2)));
        assert_eq!(f.frames(), before);
        f.system.add_window_after_selection(f.layout, wid(5));
        f.select(3); // Intentional focus change cancels transient restoration.
        let before = f.frame(3);
        f.system.remove_window(wid(5));
        assert_eq!(f.selected(), Some(wid(3)));
        assert_eq!(f.frame(3), before);
    }

    #[test]
    fn consume_expel_and_horizontal_extraction_preserve_identity_sizing_and_focus() {
        for direction in [Direction::Left, Direction::Right] {
            let mut f = Fixture::new(2);
            f.select(1);
            f.system.resize_selection_by(
                f.layout,
                -0.1,
                ResizeOrientation::Horizontal,
                HorizontalResizeAnchor::Left,
            );
            let destination_id = f.system.container_tree(f.layout).children[0].node_id;
            f.select(2);
            f.system.consume_or_expel_selection(f.layout, Direction::Left);
            assert_eq!(f.selected(), Some(wid(2)));
            assert_eq!(f.frame(2).size.width, 400.0);
            assert_eq!(
                f.system.container_tree(f.layout).children[0].node_id,
                destination_id
            );
            f.system.resize_selection_by(
                f.layout,
                0.2,
                ResizeOrientation::Vertical,
                HorizontalResizeAnchor::Left,
            );
            let offset = f.system.layouts[f.layout].viewport.start_offset();
            f.system.consume_or_expel_selection(f.layout, direction);
            assert_eq!(f.selected(), Some(wid(2)));
            assert_eq!(f.system.layouts[f.layout].viewport.start_offset(), offset);
            assert_eq!(f.frame(2).size.width, 400.0);
            let tree = f.system.container_tree(f.layout);
            let expelled = tree
                .children
                .iter()
                .find(|c| c.children[0].window_id == Some(wid(2).into()))
                .unwrap();
            assert_ne!(expelled.node_id, destination_id);
            f.system.join_selection_with_direction(
                f.layout,
                if direction == Direction::Left {
                    Direction::Right
                } else {
                    Direction::Left
                },
            );
            assert_eq!(f.selected(), Some(wid(2)));
            assert_eq!(f.frame(2).size.height, 560.0);
            assert!(f.system.move_selection(f.layout, direction));
            assert_eq!(f.selected(), Some(wid(2)));
            assert_eq!(
                f.system.window_slot(f.layout, wid(2)),
                Some(vec![usize::from(direction == Direction::Right), 0])
            );
        }
    }

    #[test]
    fn removing_the_original_window_does_not_change_column_identity() {
        let mut f = Fixture::new(2);
        let id = f.system.container_tree(f.layout).children[0].node_id;
        f.drop(2, 1, WindowDropAction::Stack);
        f.system.remove_window(wid(1));
        assert_eq!(f.system.container_tree(f.layout).children[0].node_id, id);
        assert_eq!(f.selected(), Some(wid(2)));
        f.system.replace_window(wid(2), wid(3));
        assert_eq!(f.selected(), Some(wid(3)));
        assert_eq!(f.system.container_tree(f.layout).children[0].node_id, id);
    }

    #[test]
    fn resize_preserves_its_left_edge_when_selection_still_fits() {
        let mut f = Fixture::new(3);
        f.select(2);
        f.system.center_selected_column(f.layout);
        let before = f.frames();
        f.system.resize_selection_by(
            f.layout,
            0.1,
            ResizeOrientation::Horizontal,
            HorizontalResizeAnchor::Left,
        );
        assert_eq!(f.frame(1), before[0].1);
        assert_eq!(f.frame(2).origin.x, before[1].1.origin.x);
        assert_eq!(f.frame(2).size.width, 600.0);
        assert_eq!(f.frame(3).origin.x, 850.0);
    }

    #[test]
    fn center_is_a_camera_operation_and_ordinary_focus_resumes() {
        let mut f = Fixture::new(3);
        f.select(2);
        f.system.center_selected_column(f.layout);
        assert_eq!(f.frame(2).origin.x, 250.0);
        f.select(2);
        assert_eq!(f.frame(2).origin.x, 250.0);
        f.system.center_selected_column(f.layout); // Idempotent, never toggles a mode.
        assert_eq!(f.frame(2).origin.x, 250.0);
        f.focus(Direction::Right);
        assert_eq!(f.frame(3).origin.x, 500.0);
        f.focus(Direction::Left);
        assert_eq!(f.frame(2).origin.x, 0.0);
    }

    #[test]
    fn fullscreen_restores_camera_and_reconciles_preceding_removal() {
        for within_gaps in [false, true] {
            let mut f = Fixture::new(3);
            f.gaps.outer.left = 10.0;
            f.gaps.outer.right = 10.0;
            f.prepare();
            f.select(2);
            f.system.center_selected_column(f.layout);
            let before = f.frame(2);
            if within_gaps {
                f.system.toggle_fullscreen_within_gaps_of_selection(f.layout);
            } else {
                f.system.toggle_fullscreen_of_selection(f.layout);
            }
            assert_eq!(
                f.frame(2),
                if within_gaps {
                    compute_tiling_area(f.screen, &f.gaps)
                } else {
                    f.screen
                }
            );
            f.system.remove_window(wid(1));
            if within_gaps {
                f.system.toggle_fullscreen_within_gaps_of_selection(f.layout);
            } else {
                f.system.toggle_fullscreen_of_selection(f.layout);
            }
            assert_eq!(f.frame(2), before);
        }

        let mut f = Fixture::new(2);
        f.drop(2, 1, WindowDropAction::Stack);
        f.system.center_selected_column(f.layout);
        let x = f.frame(2).origin.x;
        f.system.toggle_fullscreen_of_selection(f.layout);
        f.select(1);
        f.system.toggle_fullscreen_of_selection(f.layout);
        f.system.remove_window(wid(2)); // Another fullscreen tile is still in the column.
        f.system.toggle_fullscreen_of_selection(f.layout);
        assert_eq!(f.frame(1).origin.x, x);

        f.system.toggle_fullscreen_of_selection(f.layout);
        f.system.resize_selection_by(
            f.layout,
            0.3,
            ResizeOrientation::Horizontal,
            HorizontalResizeAnchor::Left,
        );
        f.system.toggle_fullscreen_of_selection(f.layout);
        assert_eq!(f.frame(1).origin.x, 200.0); // Reconcile the saved view with the enlarged tile.
    }

    #[test]
    fn width_height_and_axis_specific_constraints_remain_independent() {
        // Primary owner for the previous separate min/max/fixed-axis regressions.
        for (width, height, constraints) in [
            (500.0, 800.0, WindowLayoutConstraints {
                is_resizable: true,
                min_width: 500.0,
                min_height: 350.0,
                ..Default::default()
            }),
            (300.0, 800.0, WindowLayoutConstraints {
                is_resizable: true,
                max_width: 300.0,
                ..Default::default()
            }),
            (1400.0, 400.0, WindowLayoutConstraints {
                locked_width: 1400.0,
                locked_height: 400.0,
                ..Default::default()
            }),
            (1400.0, 800.0, WindowLayoutConstraints {
                is_resizable: true,
                min_width: 1400.0,
                ..Default::default()
            }),
        ] {
            let mut f = Fixture::new(1);
            f.constraints.insert(wid(1), constraints);
            assert_eq!(f.frame(1).size, CGSize::new(width, height));
        }
        let mut f = Fixture::new(2);
        f.drop(2, 1, WindowDropAction::Stack);
        f.constraints.insert(wid(1), WindowLayoutConstraints {
            locked_width: 700.0,
            locked_height: 400.0,
            min_width: 700.0,
            max_width: 700.0,
            ..Default::default()
        });
        f.constraints.insert(wid(2), WindowLayoutConstraints {
            is_resizable: true,
            max_width: 500.0,
            min_height: 350.0,
            ..Default::default()
        });
        assert_eq!(f.frame(1).size, CGSize::new(700.0, 400.0));
        assert_eq!(f.frame(2).size, CGSize::new(500.0, 400.0));

        let mut f = Fixture::new(2);
        f.constraints.insert(wid(1), WindowLayoutConstraints {
            locked_width: 350.0,
            is_resizable: false,
            ..Default::default()
        });
        let before = f.frames();
        assert_eq!(f.frame(2).origin.x, 350.0);
        f.focus(Direction::Right);
        assert_eq!(f.frames(), before);
    }

    #[test]
    fn preserved_width_and_display_defaults_obey_explicit_resize_bounds() {
        let mut f = Fixture::new(2);
        let mut settings = f.system.settings.clone();
        settings.preserve_window_sizes = true;
        settings.per_display.insert("display".into(), ScrollingWidthOverride {
            column_width_ratio: Some(0.6),
            min_column_width_ratio: Some(0.3),
            max_column_width_ratio: Some(0.7),
        });
        f.system.update_settings(&settings);
        f.constraints.insert(wid(1), WindowLayoutConstraints {
            is_resizable: true,
            locked_width: 400.0,
            ..Default::default()
        });
        assert_eq!(f.frame(1).size.width, 400.0);
        f.system.update_width_settings(settings.widths_for_display(Some("display")));
        assert_eq!(f.frame(1).size.width, 400.0);
        assert_eq!(f.frame(2).size.width, 600.0);
        f.select(1);
        for (delta, expected) in [(0.1, 500.0), (1.0, 700.0), (-1.0, 300.0)] {
            f.system.resize_selection_by(
                f.layout,
                delta,
                ResizeOrientation::Horizontal,
                HorizontalResizeAnchor::Left,
            );
            assert_eq!(f.frame(1).size.width, expected);
        }
    }

    #[test]
    fn resize_visible_stacked_row_ignores_suspended_rows() {
        for gap in [0.0, 20.0] {
            let mut f = Fixture::new(3);
            f.gaps.inner.vertical = gap;
            f.drop(2, 1, WindowDropAction::Stack);
            f.drop(3, 1, WindowDropAction::Stack);
            let hidden_height = f.frame(3).size.height;
            let hidden_slot = f.system.window_slot(f.layout, wid(3));
            f.system.set_window_participation(wid(3), false);
            f.select(1);
            let available = 800.0 - gap;
            assert_eq!(f.frame(1).size.height, available / 2.0);
            let old = f.frame(1);
            let new = CGRect::new(old.origin, CGSize::new(old.size.width, available * 0.75));
            f.system.on_window_resized(f.layout, wid(1), old, new, f.screen, &f.gaps);
            assert_eq!(f.frame(1).size.height, available * 0.75);
            assert_eq!(f.frame(2).size.height, available * 0.25);
            f.system.set_window_participation(wid(3), true);
            assert!((f.frame(3).size.height - hidden_height).abs() <= 1.0);
            assert_eq!(f.system.window_slot(f.layout, wid(3)), hidden_slot);
        }
    }

    #[test]
    fn resize_visible_stacked_row_command_ignores_suspended_rows() {
        for gap in [0.0, 20.0] {
            for orientation in [ResizeOrientation::Vertical, ResizeOrientation::Smart] {
                let mut f = Fixture::new(3);
                f.gaps.inner.vertical = gap;
                f.drop(2, 1, WindowDropAction::Stack);
                f.drop(3, 1, WindowDropAction::Stack);
                let hidden_height = f.frame(3).size.height;
                f.system.set_window_participation(wid(3), false);
                f.select(1);
                f.system.resize_selection_by(
                    f.layout,
                    0.1,
                    orientation,
                    HorizontalResizeAnchor::Left,
                );
                assert_eq!(f.frame(1).size.height, (800.0 - gap) * 0.6);
                assert_eq!(f.frame(2).size.height, (800.0 - gap) * 0.4);
                f.system.set_window_participation(wid(3), true);
                assert!((f.frame(3).size.height - hidden_height).abs() <= 1.0);
            }
        }
    }

    #[test]
    fn resize_visible_stacked_row_singleton_uses_visible_row_count() {
        for orientation in [ResizeOrientation::Vertical, ResizeOrientation::Smart] {
            let mut f = Fixture::new(2);
            f.drop(2, 1, WindowDropAction::Stack);
            let hidden_height = f.frame(2).size.height;
            f.system.set_window_participation(wid(2), false);
            f.select(1);
            f.system
                .resize_selection_by(f.layout, 0.1, orientation, HorizontalResizeAnchor::Left);
            assert_eq!(f.frame(1).size.height, 800.0);
            let expected_width = if orientation == ResizeOrientation::Smart {
                600.0
            } else {
                500.0
            };
            assert_eq!(f.frame(1).size.width, expected_width);
            f.system.set_window_participation(wid(2), true);
            assert_eq!(f.frame(2).size.height, hidden_height);
        }
    }

    #[test]
    fn resize_visible_stacked_row_preserves_requested_sizes_with_minimum_heights() {
        for suspended in [false, true] {
            for native in [false, true] {
                let mut f = Fixture::new(if suspended { 3 } else { 2 });
                f.drop(2, 1, WindowDropAction::Stack);
                if suspended {
                    f.drop(3, 1, WindowDropAction::Stack);
                    f.system.set_window_participation(wid(3), false);
                }
                for index in 1..=if suspended { 3 } else { 2 } {
                    f.constraints.insert(wid(index), WindowLayoutConstraints {
                        is_resizable: true,
                        min_height: 40.0 + index as f64 * 10.0,
                        ..Default::default()
                    });
                }
                f.select(1);
                assert_eq!(f.frame(1).size.height, 400.0);
                assert_eq!(f.frame(2).size.height, 400.0);
                let expected = if native { 600.0 } else { 480.0 };
                if native {
                    let old = f.frame(1);
                    let new = CGRect::new(old.origin, CGSize::new(old.size.width, expected));
                    f.system.on_window_resized(f.layout, wid(1), old, new, f.screen, &f.gaps);
                } else {
                    f.system.resize_selection_by(
                        f.layout,
                        0.1,
                        ResizeOrientation::Vertical,
                        HorizontalResizeAnchor::Left,
                    );
                }
                assert_eq!(
                    f.frame(1).size.height,
                    expected,
                    "suspended={suspended}, native={native}"
                );
                assert_eq!(f.frame(2).size.height, 800.0 - expected);
            }
        }
    }

    #[test]
    fn resize_visible_stacked_row_still_enforces_fixed_and_maximum_heights() {
        for fixed_sibling in [false, true] {
            let mut f = Fixture::new(3);
            f.drop(2, 1, WindowDropAction::Stack);
            f.drop(3, 1, WindowDropAction::Stack);
            f.system.set_window_participation(wid(3), false);
            f.constraints.insert(wid(1), WindowLayoutConstraints {
                is_resizable: true,
                min_height: 50.0,
                max_height: if fixed_sibling { 0.0 } else { 500.0 },
                ..Default::default()
            });
            f.constraints.insert(wid(2), WindowLayoutConstraints {
                is_resizable: !fixed_sibling,
                min_height: 60.0,
                locked_height: if fixed_sibling { 300.0 } else { 0.0 },
                ..Default::default()
            });
            f.select(1);
            let old = f.frame(1);
            let new = CGRect::new(old.origin, CGSize::new(old.size.width, 600.0));
            f.system.on_window_resized(f.layout, wid(1), old, new, f.screen, &f.gaps);
            assert_eq!(f.frame(1).size.height, 500.0, "fixed_sibling={fixed_sibling}");
            assert_eq!(f.frame(2).size.height, 300.0);
        }
    }

    #[test]
    fn smart_and_vertical_resize_preserve_width_and_actual_row_heights() {
        for orientation in [ResizeOrientation::Vertical, ResizeOrientation::Smart] {
            let mut f = Fixture::new(2);
            f.drop(2, 1, WindowDropAction::Stack);
            f.system
                .resize_selection_by(f.layout, 0.1, orientation, HorizontalResizeAnchor::Left);
            assert_eq!(f.frame(2).size, CGSize::new(500.0, 480.0));
            assert_eq!(f.frame(1).size.height, 320.0);
            let new = CGRect::new(CGPoint::ZERO, CGSize::new(500.0, 600.0));
            let old = f.frame(2);
            f.system.on_window_resized(f.layout, wid(2), old, new, f.screen, &f.gaps);
            assert_eq!(f.frame(2).size.height, 600.0);
            assert_eq!(f.frame(1).size.height, 200.0);
        }
    }

    #[test]
    fn gesture_changes_focus_only_once_after_lift() {
        for (start, travel, target, window) in [
            (1, 150.0, 0.0, 2),
            (2, 250.0, 0.0, 2), // Equidistant snaps choose the earlier position, even with active focus.
            (1, 900.0, 1000.0, 4),
            (1, 2000.0, 1000.0, 4),
        ] {
            let mut f = Fixture::new(4);
            f.select(start);
            f.prepare();
            assert!(f.system.begin_viewport_gesture(f.layout, Instant::now()));
            f.system.update_viewport_gesture(f.layout, travel, Duration::from_millis(10));
            assert_eq!(f.selected(), Some(wid(start)));
            let release = f
                .system
                .end_viewport_gesture(f.layout, Duration::from_millis(210), false)
                .unwrap();
            assert_eq!(release.offset, target);
            assert_eq!(release.window, wid(window));
            assert_eq!(f.selected(), Some(wid(window)));
            assert!(
                f.system
                    .end_viewport_gesture(f.layout, Duration::from_millis(220), false)
                    .is_none()
            );
        }
    }

    #[test]
    fn release_velocity_projects_momentum_and_idle_release_stays_nearby() {
        let mut offsets = Vec::new();
        for (drag_ms, idle_ms, pause_ms) in [(30, 0, 0), (300, 0, 0), (30, 200, 0), (10, 0, 300)] {
            let mut f = Fixture::new(4);
            f.system.begin_viewport_gesture(f.layout, Instant::now());
            f.system.update_viewport_gesture(f.layout, 0.0, Duration::from_millis(pause_ms));
            for i in 1..=6 {
                f.system.update_viewport_gesture(
                    f.layout,
                    200.0 / 6.0,
                    Duration::from_millis(pause_ms + i * drag_ms / 6),
                );
                assert_eq!(f.selected(), Some(wid(1)));
            }
            let release = f
                .system
                .end_viewport_gesture(
                    f.layout,
                    Duration::from_millis(pause_ms + drag_ms + idle_ms),
                    false,
                )
                .unwrap();
            offsets.push(release.offset);
            if idle_ms > 0 {
                assert_eq!(release.velocity, 0.0);
                assert_eq!(release.offset, 0.0);
            }
        }
        assert!(offsets[0] > offsets[1]);
        assert!(offsets[0] > offsets[2]);
        assert!(
            offsets[3] > offsets[1],
            "a pause before a flick must not dilute its velocity"
        );
    }

    #[test]
    fn release_respects_navigation_style_and_preserves_flick_momentum() {
        for style in [ScrollingFocusNavigationStyle::Niri] {
            for ((distance, speed), target) in [
                (240.0, 75.0),
                (300.0, 75.0),
                (240.0, 400.0),
                (300.0, 400.0),
                (500.0, 1000.0),
                (240.0, 3000.0),
            ]
            .into_iter()
            .zip([500.0, 500.0, 500.0, 500.0, 1000.0, 1000.0])
            {
                let mut f = Fixture::new(4);
                let mut settings = f.system.settings.clone();
                settings.focus_navigation_style = style;
                f.system.update_settings(&settings);
                f.system.begin_viewport_gesture(f.layout, Instant::now());
                f.system.update_viewport_gesture(f.layout, 0.0, Duration::ZERO);
                let steps = (distance / (speed * 0.01)) as u64;
                for i in 1..=steps {
                    f.system.update_viewport_gesture(
                        f.layout,
                        speed * 0.01,
                        Duration::from_millis(i * 10),
                    );
                }
                let release = f
                    .system
                    .end_viewport_gesture(f.layout, Duration::from_millis(steps * 10), false)
                    .unwrap();
                assert!(
                    (release.offset - target).abs() < 0.001,
                    "style={style:?}, distance={distance}, speed={speed}, offset={}",
                    release.offset
                );
                assert!(release.velocity > 0.0, "slow release must not discard velocity");
            }
        }
    }

    #[test]
    fn niri_release_snaps_variable_width_columns_and_both_oversized_edges() {
        for (widths, travel, target, selected) in [
            ([300.0, 700.0, 400.0], 260.0, 300.0, 2),
            ([300.0, 700.0, 400.0], 370.0, 400.0, 3),
            ([500.0, 1400.0, 500.0], 540.0, 500.0, 2),
            ([500.0, 1400.0, 500.0], 860.0, 900.0, 2),
        ] {
            let mut f = Fixture::new(3);
            for (i, width) in widths.into_iter().enumerate() {
                f.constraints.insert(wid(i as u32 + 1), WindowLayoutConstraints {
                    locked_width: width,
                    ..Default::default()
                });
            }
            f.prepare();
            assert!(f.system.begin_viewport_gesture(f.layout, Instant::now()));
            f.system.update_viewport_gesture(f.layout, travel, Duration::from_millis(10));
            assert_eq!(f.selected(), Some(wid(1)));
            let release = f
                .system
                .end_viewport_gesture(f.layout, Duration::from_millis(210), false)
                .unwrap();
            assert_eq!(release.from_offset, travel);
            assert_eq!(release.offset, target);
            assert_eq!(release.window, wid(selected));
        }
    }

    #[test]
    fn niri_flick_selects_the_furthest_visible_column_in_each_direction() {
        for (start, delta, target, selected) in [(1, 20.0, 1000.0, 4), (4, -20.0, 0.0, 1)] {
            let mut f = Fixture::new(4);
            f.select(start);
            f.prepare();
            assert!(f.system.begin_viewport_gesture(f.layout, Instant::now()));
            f.system.update_viewport_gesture(f.layout, 0.0, Duration::ZERO);
            for i in 1..=6 {
                f.system.update_viewport_gesture(f.layout, delta, Duration::from_millis(i * 10));
                assert_eq!(f.selected(), Some(wid(start)));
            }
            let release = f
                .system
                .end_viewport_gesture(f.layout, Duration::from_millis(60), false)
                .unwrap();
            assert_eq!(release.offset, target);
            assert_eq!(release.window, wid(selected));
            assert_eq!(release.velocity.signum(), delta.signum());
        }
    }

    #[test]
    fn structural_edits_rebase_an_ongoing_gesture_without_changing_focus() {
        let mut f = Fixture::new(4);
        f.select(3);
        f.system.begin_viewport_gesture(f.layout, Instant::now());
        f.system.update_viewport_gesture(f.layout, 30.0, Duration::from_millis(10));
        let x = f.frame(3).origin.x;
        f.system.remove_window(wid(1));
        assert_eq!(f.frame(3).origin.x, x);
        assert_eq!(f.selected(), Some(wid(3)));
        f.system.update_viewport_gesture(f.layout, 20.0, Duration::from_millis(20));
        assert_eq!(f.frame(3).origin.x, x - 20.0);
        assert_eq!(f.selected(), Some(wid(3)));
        let release = f
            .system
            .end_viewport_gesture(f.layout, Duration::from_millis(220), false)
            .unwrap();
        assert_eq!(release.from_offset, 50.0);
        assert_eq!(release.offset, 0.0);
        assert_eq!(release.window, wid(3));
        assert_eq!(f.frame(3).origin.x, 500.0);
    }

    #[test]
    fn native_parking_uses_physical_edges_and_logical_geometry_keeps_rows() {
        let mut f = Fixture::new(5);
        f.screen.origin = CGPoint::new(1200.0, -200.0);
        f.gaps.outer.left = 20.0;
        f.gaps.outer.right = 20.0;
        f.gaps.inner.horizontal = 17.0;
        f.gaps.inner.vertical = 11.0;
        f.drop(5, 4, WindowDropAction::Stack);
        f.select(1);
        let logical = f.frames();
        let native: Vec<_> = presented_frames(&f.system, f.layout).collect();
        for index in 0..3 {
            assert!((logical[index + 1].1.origin.x - logical[index].1.max().x - 17.0).abs() <= 1.0);
        }
        assert_eq!(logical[3].1.origin.x, logical[4].1.origin.x);
        assert!((logical[4].1.origin.y - logical[3].1.max().y - 11.0).abs() <= 1.0);
        assert_eq!(native[3].1.origin.x, f.screen.max().x - 1.0);
        assert!(logical[3].1.origin.x > native[3].1.origin.x);
        assert_eq!(presented_frames(&f.system, f.layout).collect::<Vec<_>>(), native);
    }

    #[test]
    fn stacking_active_columns_skips_suspended_right_neighbor() {
        let mut f = Fixture::new(4);
        f.system.set_window_participation(wid(2), false);
        f.select(1);
        f.system
            .apply_stacking_to_parent_of_selection(f.layout, StackDefaultOrientation::Horizontal);
        assert_eq!(f.frame(1).size.height, 400.0);
        assert_eq!(f.frame(3).size.height, 400.0);
        assert_eq!(f.frame(4).size.height, 800.0);
        assert_eq!(column_members(&f), vec![
            vec![wid(1), wid(3)],
            vec![wid(2)],
            vec![wid(4)]
        ]);
        assert_eq!(f.selected(), Some(wid(1)));
    }

    #[test]
    fn stacking_active_columns_falls_back_to_visible_left_neighbor() {
        let mut f = Fixture::new(4);
        f.system.set_window_participation(wid(2), false);
        f.system.set_window_participation(wid(4), false);
        f.select(3);
        f.system
            .apply_stacking_to_parent_of_selection(f.layout, StackDefaultOrientation::Horizontal);
        assert_eq!(f.frame(3).size.height, 400.0);
        assert_eq!(f.frame(1).size.height, 400.0);
        assert_eq!(column_members(&f), vec![
            vec![wid(2)],
            vec![wid(3), wid(1)],
            vec![wid(4)]
        ]);
        assert_eq!(f.selected(), Some(wid(3)));
    }

    #[test]
    fn stacking_active_columns_leaves_suspended_only_neighbors_unchanged() {
        for selected in [1, 2, 3] {
            let mut f = Fixture::new(3);
            f.select(selected);
            for index in 1..=3 {
                if index != selected {
                    f.system.set_window_participation(wid(index), false);
                }
            }
            let before = column_members(&f);
            assert!(
                f.system
                    .apply_stacking_to_parent_of_selection(
                        f.layout,
                        StackDefaultOrientation::Horizontal,
                    )
                    .is_empty()
            );
            assert_eq!(column_members(&f), before);
            assert_eq!(f.frame(selected).size.height, 800.0);
            for index in 1..=3 {
                f.system.set_window_participation(wid(index), true);
            }
            assert_eq!(column_members(&f), before);
        }
    }

    #[test]
    fn stacking_active_columns_retains_suspended_rows_in_a_visible_target() {
        let mut f = Fixture::new(4);
        f.drop(4, 3, WindowDropAction::Stack);
        f.system.set_window_participation(wid(2), false);
        f.system.set_window_participation(wid(4), false);
        f.select(1);
        let raised = f
            .system
            .apply_stacking_to_parent_of_selection(f.layout, StackDefaultOrientation::Horizontal);
        assert_eq!(raised, vec![wid(3)]);
        assert_eq!(column_members(&f), vec![vec![wid(1), wid(3), wid(4)], vec![
            wid(2)
        ]]);
        assert_eq!(f.frame(1).size.height, 400.0);
        assert_eq!(f.frame(3).size.height, 400.0);
        assert!(!f.system.window_participates(wid(4)));
        f.system.set_window_participation(wid(4), true);
        for index in [1, 3, 4] {
            assert!((f.frame(index).size.height - 800.0 / 3.0).abs() <= 1.0);
        }
        assert_eq!(f.selected(), Some(wid(1)));
    }

    #[test]
    fn stacking_active_columns_unstack_preserves_suspended_rows_without_raising_them() {
        let mut f = Fixture::new(3);
        f.drop(2, 1, WindowDropAction::Stack);
        f.drop(3, 2, WindowDropAction::Stack);
        f.system.set_window_participation(wid(2), false);
        f.select(1);
        let raised = f
            .system
            .unstack_parent_of_selection(f.layout, StackDefaultOrientation::Horizontal);
        assert_eq!(raised, vec![wid(1), wid(3)]);
        assert_eq!(column_members(&f), vec![vec![wid(1)], vec![wid(2)], vec![wid(
            3
        )]]);
        assert!(!f.system.window_participates(wid(2)));
        assert_eq!(f.frame(1).size.height, 800.0);
        assert_eq!(f.frame(3).size.height, 800.0);
        assert_eq!(f.selected(), Some(wid(1)));
        f.system.set_window_participation(wid(2), true);
        assert_eq!(f.frame(2).size.height, 800.0);
        assert_eq!(column_members(&f), vec![vec![wid(1)], vec![wid(2)], vec![wid(
            3
        )]]);
    }

    #[test]
    fn dropping_a_focused_tile_moves_it_to_the_drop_location() {
        use crate::sys::geometry::CGRectExt;

        for (source, target, action) in [
            (2, 1, WindowDropAction::Swap),
            (2, 1, WindowDropAction::Insert(Direction::Left)),
            (1, 2, WindowDropAction::Swap),
            (1, 2, WindowDropAction::Insert(Direction::Right)),
        ] {
            let mut f = Fixture::new(3);
            f.select(source);
            let target_frame = f.frame(target);
            let mut drop_point = target_frame.mid();
            match action {
                WindowDropAction::Insert(Direction::Left) => {
                    drop_point.x = target_frame.min().x + 10.0
                }
                WindowDropAction::Insert(Direction::Right) => {
                    drop_point.x = target_frame.max().x - 10.0
                }
                _ => {}
            }

            f.drop(source, target, action);

            assert_eq!(f.selected(), Some(wid(source)));
            let frame = f.frame(source);
            assert!(
                frame.contains(drop_point),
                "{action:?}: dropped window {frame:?} should contain {drop_point:?}"
            );
        }
    }

    #[test]
    fn drop_swap_stack_and_unstack_share_the_same_structural_operations() {
        let mut f = Fixture::new(3);
        f.drop(2, 1, WindowDropAction::Insert(Direction::Down));
        assert_eq!(f.system.window_slot(f.layout, wid(2)), Some(vec![0, 1]));
        f.drop(3, 2, WindowDropAction::Swap);
        assert_eq!(f.selected(), Some(wid(2)));
        assert_eq!(f.system.window_slot(f.layout, wid(2)), Some(vec![1, 0]));
        let moved = f
            .system
            .apply_stacking_to_parent_of_selection(f.layout, StackDefaultOrientation::Vertical);
        assert_eq!(moved, vec![wid(1), wid(3)]);
        assert_eq!(f.selected(), Some(wid(2)));
        let x = f.frame(2).origin.x;
        f.system
            .unstack_parent_of_selection(f.layout, StackDefaultOrientation::Vertical);
        assert_eq!(f.frame(2).origin.x, x);
        assert_eq!(f.system.all_windows_in_layout(f.layout), vec![
            wid(2),
            wid(1),
            wid(3)
        ]);
    }

    #[test]
    fn app_reconciliation_honors_reloaded_insertion_policy() {
        for insertion in [
            WindowInsertionPoint::NextToSelection,
            WindowInsertionPoint::EndOfTree,
        ] {
            let mut f = Fixture::new(2);
            let mut settings = f.system.settings.clone();
            settings.base.window_insertion_point = Some(insertion);
            f.system.update_settings(&settings);
            f.system.set_windows_for_app(f.layout, 1, vec![wid(1), wid(2), wid(3)]);
            let expected = if insertion == WindowInsertionPoint::EndOfTree {
                vec![wid(1), wid(2), wid(3)]
            } else {
                vec![wid(1), wid(3), wid(2)]
            };
            assert_eq!(f.system.all_windows_in_layout(f.layout), expected);
        }
    }

    #[test]
    fn persistence_clone_and_cross_layout_transfer_preserve_column_state() {
        let mut f = Fixture::new(3);
        f.drop(2, 1, WindowDropAction::Stack);
        f.select(2);
        f.system.center_selected_column(f.layout);
        let tree = f.system.container_tree(f.layout);
        let frames = f.frames();
        let clone = f.system.clone_layout(f.layout);
        assert_eq!(f.system.container_tree(clone), tree);
        assert_eq!(presented_frames(&f.system, clone).collect::<Vec<_>>(), frames);
        let text = ron::to_string(&f.system).unwrap();
        let mut restored: ScrollingLayoutSystem = ron::from_str(&text).unwrap();
        restored.update_settings(&f.system.settings);
        restored.prepare_layout(f.layout, f.screen, &f.constraints, &f.gaps);
        assert_eq!(restored.container_tree(f.layout), tree);
        assert_eq!(presented_frames(&restored, f.layout).collect::<Vec<_>>(), frames);
        f.system.select_window(clone, wid(3));
        f.system.center_selected_column(clone);
        let old_x = f
            .system
            .calculate_frames(clone, f.screen, &f.constraints, &f.gaps, false)
            .into_iter()
            .find(|(w, _)| *w == wid(3))
            .unwrap()
            .1
            .origin
            .x;
        let mut resized_restore: ScrollingLayoutSystem =
            ron::from_str(&ron::to_string(&f.system).unwrap()).unwrap();
        resized_restore.update_settings(&f.system.settings);
        let wider = CGRect::new(CGPoint::ZERO, CGSize::new(1600.0, 800.0));
        resized_restore.prepare_layout(clone, wider, &f.constraints, &f.gaps);
        let new_x = resized_restore
            .calculate_frames(clone, wider, &f.constraints, &f.gaps, false)
            .into_iter()
            .find(|(w, _)| *w == wid(3))
            .unwrap()
            .1
            .origin
            .x;
        assert_eq!(new_x, old_x);

        let destination = f.system.create_layout();
        f.system.move_selection_to_layout_after_selection(f.layout, destination);
        assert_eq!(f.system.selected_window(destination), Some(wid(2)));
        assert_eq!(f.selected(), Some(wid(1)));
        assert!(!f.system.contains_window(f.layout, wid(2)));
        f.system.add_window_after_selection(f.layout, wid(4));
        let ids: Vec<_> =
            f.system.container_tree(f.layout).children.iter().map(|c| c.node_id).collect();
        assert_ne!(ids[0], ids[1]);
    }

    #[test]
    fn empty_short_strip_and_invalid_input_never_produce_invalid_frames() {
        for count in 0..=2 {
            let mut f = Fixture::new(count);
            f.system.scroll_by_delta(f.layout, f64::NAN);
            f.system.scroll_by_delta(f.layout, 100.0);
            f.system.snap_to_nearest_column(f.layout);
            for (_, frame) in f.frames() {
                assert!(frame.origin.x.is_finite());
                assert!(frame.size.width > 0.0);
            }
            // Restart/discovery can suspend every canonical column before the first prepare.
            f.system.layouts[f.layout].geometry = None;
            f.system.layouts[f.layout].viewport = Viewport::Uninitialized;
            for index in 1..=count {
                f.system.set_window_participation(wid(index), false);
            }
            f.prepare();
            assert!(f.frames().is_empty());
            assert_eq!(f.system.snap_to_nearest_column(f.layout), None);
            assert!(!f.system.begin_viewport_gesture(f.layout, Instant::now()));
            for index in (1..=count).rev() {
                f.system.set_window_participation(wid(index), true);
            }
            assert_eq!(f.frames().len(), count as usize);
            for index in 1..=count {
                f.system.remove_window(wid(index));
            }
            assert_eq!(f.selected(), None);
            assert!(presented_frames(&f.system, f.layout).next().is_none());
            assert!(!f.system.begin_viewport_gesture(f.layout, Instant::now()));
        }
    }
    #[test]
    fn old_scrolling_snapshots_migrate_identity_sizing_and_selected_row() {
        let first = ron::to_string(&wid(1)).unwrap();
        let second = ron::to_string(&wid(2)).unwrap();
        let text = format!(
            "(columns:[(node_id:42,windows:[{first},{second}],width_offset:0.1,width_overridden:true,height_weights:[1.0,1.0])],selected:Some({second}),column_width_ratio:0.5,fullscreen:[],fullscreen_within_gaps:[])"
        );
        let state: LayoutState = ron::from_str(&text).unwrap();
        let mut system = ScrollingLayoutSystem::default();
        let layout = system.layouts.insert(state);
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000.0, 800.0));
        system.prepare_layout(layout, screen, &HashMap::default(), &GapSettings::default());
        assert_eq!(system.selected_window(layout), Some(wid(2)));
        assert_eq!(system.container_tree(layout).children[0].node_id, 42);
        assert_eq!(
            presented_frames(&system, layout).next().unwrap().1.size.width,
            600.0
        );
        system.add_window_after_selection(layout, wid(3));
        assert_ne!(system.container_tree(layout).children[1].node_id, 42);
    }
    #[test]
    fn gesture_edges_reverse_while_remaining_bounded() {
        for direction in [-1.0, 1.0] {
            let mut f = Fixture::new(4);
            let bounds = f.system.layouts[f.layout].geometry.as_ref().unwrap().bounds;
            let edge = if direction < 0.0 { bounds.0 } else { bounds.1 };
            f.system.layouts[f.layout].viewport = Viewport::Static(edge);
            assert!(f.system.begin_viewport_gesture(f.layout, Instant::now()));
            let before = f.frame(1).origin.x;
            for (time, delta, excess) in [(10, 200.0, 0.2), (20, -75.0, 0.125), (30, -125.0, 0.0)] {
                assert_eq!(
                    f.system.update_viewport_gesture(
                        f.layout,
                        direction * delta,
                        Duration::from_millis(time),
                    ),
                    Some(0.0)
                );
                assert_eq!(f.frame(1).origin.x, before);
                assert!((f.system.gesture_overscroll(f.layout) - direction * excess).abs() < 1e-9);
                assert_eq!(f.system.layouts[f.layout].motion.velocity(), 0.0);
            }
            assert_eq!(
                f.system.update_viewport_gesture(
                    f.layout,
                    -direction * 40.0,
                    Duration::from_millis(40),
                ),
                Some(-direction * 40.0)
            );
            assert_eq!(f.frame(1).origin.x, before + direction * 40.0);
            assert_eq!(f.system.gesture_overscroll(f.layout), 0.0);
            assert_eq!(f.system.layouts[f.layout].motion.velocity().signum(), -direction);
        }
    }
    #[test]
    fn niri_projection_selects_near_medium_and_far_snaps_in_both_directions() {
        for direction in [-1.0, 1.0] {
            for (speed, extra) in [(75.0_f64, 0.0), (400.0, 500.0), (2000.0, 1000.0)] {
                let mut f = Fixture::new(8);
                f.system.layouts[f.layout].viewport = Viewport::Static(1500.0);
                f.system.begin_viewport_gesture(f.layout, Instant::now());
                f.system.update_viewport_gesture(f.layout, 0.0, Duration::ZERO);
                let steps = (200.0 / (speed * 0.01)).ceil() as u64;
                for i in 1..=steps {
                    f.system.update_viewport_gesture(
                        f.layout,
                        direction * 200.0 / steps as f64,
                        Duration::from_millis(i * 10),
                    );
                }
                let release = f
                    .system
                    .end_viewport_gesture(f.layout, Duration::from_millis(steps * 10), false)
                    .unwrap();
                assert_eq!(release.offset, 1500.0 + direction * extra);
                assert_eq!(release.velocity.signum(), direction);
                assert!((release.from_offset - (1500.0 + direction * 200.0)).abs() < 1e-8);
            }
        }
    }

    #[test]
    fn recent_motion_discards_idle_time_and_rejects_backwards_timestamps() {
        let mut history = MotionHistory::default();
        history.push(0.0, Duration::ZERO);
        history.push(10.0, Duration::from_millis(10));
        history.push(10.0, Duration::from_millis(20));
        assert_eq!(history.velocity(), 1000.0);
        assert!(!history.push(900.0, Duration::from_millis(19)));
        assert_eq!(history.velocity(), 1000.0);
        history.push(0.0, Duration::from_millis(171));
        assert_eq!(history.velocity(), 0.0);
        for i in 18..=30 {
            history.push(0.0, Duration::from_millis(i * 10));
        }
        history.push(10.0, Duration::from_millis(310));
        history.push(10.0, Duration::from_millis(320));
        history.push(0.0, Duration::from_millis(320));
        assert_eq!(
            history.velocity(),
            1000.0,
            "fresh flick excludes preceding stationary time"
        );

        let mut f = Fixture::new(4);
        f.system.begin_viewport_gesture(f.layout, Instant::now());
        f.system.update_viewport_gesture(f.layout, 20.0, Duration::from_millis(20));
        assert!(
            f.system
                .update_viewport_gesture(f.layout, 900.0, Duration::from_millis(19))
                .is_none()
        );
        assert_eq!(f.system.layouts[f.layout].viewport.offset(), 20.0);
    }

    #[test]
    fn normalized_motion_and_overscroll_use_working_width_with_outer_gaps() {
        let mut f = Fixture::new(4);
        f.gaps.outer.left = 100.0;
        f.gaps.outer.right = 50.0;
        f.prepare();
        f.system.begin_viewport_gesture(f.layout, Instant::now());
        let from = f.system.layouts[f.layout].viewport.offset();
        // The input actor applies sensitivity 4 to quarter-pad travel.
        assert_eq!(
            f.system.update_viewport_gesture_normalized(
                f.layout,
                0.25 * 4.0,
                Duration::from_millis(10)
            ),
            Some(850.0)
        );
        assert_eq!(f.system.layouts[f.layout].viewport.offset(), from + 850.0);
        assert_eq!(
            f.system
                .update_viewport_gesture_normalized(f.layout, 0.25, Duration::from_millis(20)),
            Some(0.0)
        );
        assert_eq!(
            f.system.gesture_overscroll(f.layout),
            0.25,
            "workspace handoff uses working widths even with outer gaps"
        );
    }

    #[test]
    fn release_camera_spring_interrupts_continuously_and_finishes_exactly() {
        for (animate, direction) in [(false, -1.0), (false, 1.0), (true, -1.0), (true, 1.0)] {
            let mut f = Fixture::new(8);
            let from = if direction > 0.0 { 0.0 } else { 3000.0 };
            f.system.layouts[f.layout].viewport = Viewport::Static(from);
            f.system.begin_viewport_gesture(f.layout, Instant::now());
            f.system.update_viewport_gesture(f.layout, 0.0, Duration::ZERO);
            f.system.update_viewport_gesture(
                f.layout,
                direction * 150.0,
                Duration::from_millis(50),
            );
            f.system.update_viewport_gesture(
                f.layout,
                direction * 150.0,
                Duration::from_millis(100),
            );
            let release = f
                .system
                .end_viewport_gesture(f.layout, Duration::from_millis(100), animate)
                .unwrap();
            assert_eq!(release.offset, 1500.0);
            if !animate {
                assert_eq!(f.system.layouts[f.layout].viewport.offset(), 1500.0);
                let (mut p, _) = f.system.presentation(f.layout).unwrap();
                assert!(!p.sample(Instant::now(), 1.0));
                continue;
            }
            assert_eq!(
                f.system.layouts[f.layout].viewport.offset(),
                from + direction * 300.0
            );
            let Viewport::Animation(spring) = &f.system.layouts[f.layout].viewport else {
                panic!("release spring")
            };
            let started = spring.started;
            let (mut p, _) = f.system.presentation(f.layout).unwrap();
            let mut previous = from + direction * 300.0;
            for ms in [1, 10, 40, 80] {
                assert!(p.sample(started + Duration::from_millis(ms), 1.0));
                let current = p.offset();
                assert!(
                    (current - previous) * direction > 0.0
                        && (release.offset - current) * direction > 0.0
                );
                if ms == 1 {
                    assert!((current - previous - direction * 3.0).abs() < 0.5);
                }
                previous = current;
            }
            let now = started + Duration::from_millis(80);
            f.system.commit_presented_viewport(f.layout, &p.snapshot(now));
            f.system.begin_viewport_gesture(f.layout, now);
            assert_eq!(f.system.layouts[f.layout].viewport.offset(), previous);
            f.system.update_viewport_gesture(
                f.layout,
                direction * 20.0,
                Duration::from_millis(110),
            );
            assert_eq!(
                f.system.layouts[f.layout].viewport.offset(),
                previous + direction * 20.0
            );
            let second = f
                .system
                .end_viewport_gesture(f.layout, Duration::from_millis(310), true)
                .unwrap();
            assert_eq!(second.from_offset, previous + direction * 20.0);
            let (mut p, _) = f.system.presentation(f.layout).unwrap();
            assert!(!p.sample(Instant::now() + Duration::from_secs(2), 1.0));
            f.system.commit_presented_viewport(f.layout, &p.snapshot(Instant::now()));
            assert!(
                matches!(f.system.layouts[f.layout].viewport, Viewport::Static(x) if x == second.offset)
            );
        }
    }

    #[test]
    fn queued_focus_targets_preserve_the_start_across_column_removal() {
        let mut f = Fixture::new(4);
        f.system.select_window(f.layout, wid(3));
        f.system.select_window(f.layout, wid(4));
        let (p, _) = f.system.presentation(f.layout).unwrap();
        assert_eq!((p.offset(), p.target()), (0.0, 1000.0));
        let snapshot = p.snapshot(Instant::now());
        assert_eq!((snapshot.offset, snapshot.target), (0.0, 1000.0));

        // Removing an earlier column moves both positions by its width.
        f.system.remove_window(wid(1));
        let frames = f.frames();
        assert_eq!(
            frames.iter().find(|(id, _)| *id == wid(4)).unwrap().1.origin.x,
            500.0
        );
        let (mut p, _) = f.system.presentation(f.layout).unwrap();
        assert_eq!((p.offset(), p.target()), (-500.0, 500.0));

        // Animation disabled and layout cloning both keep the requested layout.
        let clone = f.system.clone_layout(f.layout);
        let (cloned, _) = f.system.presentation(clone).unwrap();
        assert_eq!((cloned.offset(), cloned.target()), (500.0, 500.0));
        p.finish();
        f.system.commit_presented_viewport(f.layout, &p.snapshot(Instant::now()));
        assert_eq!((p.offset(), p.target()), (500.0, 500.0));
        assert_eq!(f.frames(), frames);
    }

    #[test]
    fn focus_during_camera_motion_uses_the_semantic_target() {
        let mut f = Fixture::new(4);
        let state = &mut f.system.layouts[f.layout];
        state.activate(wid(3));
        state.viewport = Viewport::Animation(CameraSpring::new(0.0, 500.0, 0.0, Instant::now()));
        f.system.select_window(f.layout, wid(2));
        let state = &f.system.layouts[f.layout];
        assert_eq!(state.selected(&f.system.inactive), Some(wid(2)));
        assert!(matches!(&state.viewport, Viewport::Animation(s) if s.target == 500.0));
        let (mut p, _) = f.system.presentation(f.layout).unwrap();
        p.finish();
        f.system.commit_presented_viewport(f.layout, &p.snapshot(Instant::now()));
        assert_eq!(f.system.layouts[f.layout].viewport.offset(), 500.0);
    }

    #[test]
    fn camera_retarget_and_rebase_preserve_position_and_velocity() {
        let f = Fixture::new(4);
        let (mut p, frames) = f.system.presentation(f.layout).unwrap();
        let start = Instant::now();
        p.viewport = Viewport::Static(800.0);
        p.retarget(100.0, 150.0, start, Duration::from_millis(300));
        let now = start + Duration::from_millis(30);
        p.sample(now, 1.0);
        let (position, velocity) = p.position_velocity(now);
        assert!(velocity > 0.0);
        p.viewport = Viewport::Static(900.0);
        p.retarget(position, velocity, now, Duration::from_millis(300));
        let Viewport::Animation(spring) = &p.viewport else {
            panic!("spring")
        };
        let (next_position, next_velocity) = spring.position_velocity(now);
        assert!((position - next_position).abs() < 1e-9);
        assert!((velocity - next_velocity).abs() < 1e-9);
        let (_, world, fixed) = frames[0];
        let before_rebase = p.frame_at_offset(world, fixed, 2.0, p.offset());
        p.viewport.rebase(40.0);
        let mut rebased_world = world;
        rebased_world.origin.x += 40.0;
        assert_eq!(
            p.frame_at_offset(rebased_world, fixed, 2.0, p.offset()),
            before_rebase
        );
        let Viewport::Animation(spring) = &p.viewport else {
            panic!("spring")
        };
        let (rebased_position, rebased_velocity) = spring.position_velocity(now);
        assert!((rebased_position - position - 40.0).abs() < 1e-9);
        assert!((rebased_velocity - velocity).abs() < 1e-9);
        assert!(!p.sample(now + Duration::from_secs(2), 1.0));
        assert_eq!(p.offset(), 940.0);
    }

    #[test]
    fn camera_response_follows_duration_without_a_terminal_jump() {
        let start = Instant::now();
        for distance in [2.0, 200.0, 4000.0] {
            let fast =
                CameraSpring::with_duration(0.0, distance, 0.0, start, Duration::from_millis(150));
            let slow =
                CameraSpring::with_duration(0.0, distance, 0.0, start, Duration::from_millis(300));
            for fraction in [0.0, 0.1, 0.5, 0.9] {
                let a = fast.position_velocity(start + Duration::from_secs_f64(0.15 * fraction));
                let b = slow.position_velocity(start + Duration::from_secs_f64(0.3 * fraction));
                assert!((a.0 - b.0).abs() < 1e-8);
                assert!((a.1 - 2.0 * b.1).abs() < 1e-7);
                assert!((0.0..=distance).contains(&a.0));
            }
            let f = Fixture::new(4);
            let (mut p, _) = f.system.presentation(f.layout).unwrap();
            p.viewport = Viewport::Static(distance);
            p.retarget(0.0, 0.0, start, Duration::from_millis(300));
            for tick in 1..120 {
                let now = start + Duration::from_secs_f64(tick as f64 / 120.0);
                let before = p.position_velocity(now).0;
                if !p.sample(now, 2.0) {
                    assert!((before - distance).abs() <= 0.125);
                    assert_eq!(p.offset(), distance);
                    break;
                }
                assert!(tick < 119, "camera must settle without an invisible tail");
            }
        }
        let mut instant = CameraSpring::with_duration(20.0, 700.0, 900.0, start, Duration::ZERO);
        assert_eq!(instant.position_velocity(start), (700.0, 0.0));
        assert!(instant.sample(start, 2.0));
    }

    #[test]
    fn reversing_a_repeated_focus_pan_preserves_its_visible_motion() {
        let start = Instant::now();
        let duration = Duration::from_millis(300);
        let mut spring = CameraSpring::with_duration(0.0, 500.0, 0.0, start, duration);
        let mut now = start;
        for target in [1000.0, 1500.0, 0.0] {
            now += Duration::from_millis(45);
            let (position, velocity) = spring.position_velocity(now);
            spring = CameraSpring::with_duration(position, target, velocity, now, duration);
            let (next_position, next_velocity) = spring.position_velocity(now);
            assert!((position - next_position).abs() < 1e-8);
            assert!((velocity - next_velocity).abs() < 1e-8);
        }
        let (position, velocity) = spring.position_velocity(now + Duration::from_millis(80));
        assert!(position >= 0.0);
        assert!(velocity < 0.0, "reversed input must change direction promptly");
        assert!(spring.sample(now + Duration::from_secs(1), 2.0));
    }

    #[test]
    fn committing_a_camera_keeps_its_configured_response() {
        let mut f = Fixture::new(4);
        let (mut p, _) = f.system.presentation(f.layout).unwrap();
        let start = Instant::now();
        p.viewport = Viewport::Static(500.0);
        p.retarget(0.0, 100.0, start, Duration::from_millis(150));
        let now = start + Duration::from_millis(30);
        p.sample(now, 2.0);
        f.system.commit_presented_viewport(f.layout, &p.snapshot(now));
        let (restored, _) = f.system.presentation(f.layout).unwrap();
        let later = now + Duration::from_millis(20);
        let expected = p.position_velocity(later);
        let actual = restored.position_velocity(later);
        assert!((expected.0 - actual.0).abs() < 1e-8);
        assert!((expected.1 - actual.1).abs() < 1e-8);
    }

    #[test]
    fn saving_during_edge_resistance_restores_the_logical_resting_position() {
        let mut f = Fixture::new(4);
        f.system.begin_viewport_gesture(f.layout, Instant::now());
        f.system.update_viewport_gesture(f.layout, -200.0, Duration::from_millis(20));
        let (p, _) = f.system.presentation(f.layout).unwrap();
        assert!(p.rendered_offset() < p.offset());
        let mut restored: ScrollingLayoutSystem =
            ron::from_str(&ron::to_string(&f.system).unwrap()).unwrap();
        restored.prepare_layout(f.layout, f.screen, &f.constraints, &f.gaps);
        let (restored, _) = restored.presentation(f.layout).unwrap();
        assert_eq!(restored.offset(), p.offset());
        assert_eq!(restored.rendered_offset(), p.offset());
    }

    #[test]
    fn resisted_edges_preserve_logical_travel_and_release_from_visible_position() {
        for direction in [-1.0, 1.0] {
            let mut f = Fixture::new(4);
            let bounds = f.system.layouts[f.layout].geometry.as_ref().unwrap().bounds;
            let edge = if direction < 0.0 { bounds.0 } else { bounds.1 };
            f.system.layouts[f.layout].viewport = Viewport::Static(edge);
            f.system.begin_viewport_gesture(f.layout, Instant::now());
            f.system.update_viewport_gesture(f.layout, 0.0, Duration::ZERO);
            f.system.update_viewport_gesture(
                f.layout,
                direction * 200.0,
                Duration::from_millis(20),
            );
            let (mut p, frames) = f.system.presentation(f.layout).unwrap();
            let visual = p.rendered_offset();
            assert_eq!(p.offset(), edge);
            assert!((visual - edge) * direction > 0.0);
            assert!((visual - edge).abs() < 40.0);
            let (window, world, fixed) = frames
                .iter()
                .find(|(id, _, _)| *id == if direction < 0.0 { wid(1) } else { wid(4) })
                .copied()
                .unwrap();
            let drawn = p.frame_at_offset(world, fixed, 2.0, visual);
            assert_ne!(drawn, p.frame_at_offset(world, fixed, 2.0, edge));
            p.update(-direction * 0.075, Duration::from_millis(30));
            assert!((p.rendered_offset() - edge).abs() < (visual - edge).abs());
            f.system.commit_presented_viewport(f.layout, &p.snapshot(Instant::now()));
            assert!((f.system.gesture_overscroll(f.layout) - direction * 0.125).abs() < 1e-9);
            let (before_release, _) = f.system.presentation(f.layout).unwrap();
            let presented = before_release.rendered_offset();
            let release = f
                .system
                .end_viewport_gesture(f.layout, Duration::from_millis(30), true)
                .unwrap();
            assert_eq!(release.from_offset, presented);
            let (mut returning, frames) = f.system.presentation(f.layout).unwrap();
            let (_, world, fixed) =
                frames.iter().find(|(id, _, _)| *id == window).copied().unwrap();
            assert_eq!(returning.rendered_offset(), presented);
            assert_eq!(
                returning.frame_at_offset(world, fixed, 2.0, returning.rendered_offset()),
                before_release.frame_at_offset(world, fixed, 2.0, presented)
            );
            assert!(!returning.sample(Instant::now() + Duration::from_secs(2), 2.0));
            assert_eq!(returning.offset(), release.offset);
            assert_eq!(release.offset, edge);
        }
        for width in [200.0, 1000.0, 10000.0] {
            let limit = (width * 0.04_f64).min(48.0);
            for raw in [1.0, 100.0, 10000.0] {
                let visual = resisted_overflow(raw, limit);
                assert!(visual > 0.0 && visual < limit && visual < raw);
                assert_eq!(resisted_overflow(-raw, limit), -visual);
            }
        }
    }

    #[test]
    fn regrabbing_an_edge_return_preserves_position_without_inheriting_a_workspace_swipe() {
        for direction in [-1.0, 1.0] {
            let mut f = Fixture::new(4);
            let bounds = f.system.layouts[f.layout].geometry.as_ref().unwrap().bounds;
            let edge = if direction < 0.0 { bounds.0 } else { bounds.1 };
            f.system.layouts[f.layout].viewport = Viewport::Static(edge);
            f.system.begin_viewport_gesture(f.layout, Instant::now());
            f.system.update_viewport_gesture(f.layout, 0.0, Duration::ZERO);
            f.system.update_viewport_gesture(
                f.layout,
                direction * 300.0,
                Duration::from_millis(30),
            );
            f.system
                .end_viewport_gesture(f.layout, Duration::from_millis(30), true)
                .unwrap();
            let Viewport::Animation(spring) = &f.system.layouts[f.layout].viewport else {
                panic!("release spring");
            };
            let now = spring.started + Duration::from_millis(20);
            let (mut previous, _) = f.system.presentation(f.layout).unwrap();
            previous.sample(now, 2.0);
            let visible = previous.rendered_offset();
            f.system.commit_presented_viewport(f.layout, &previous.snapshot(now));
            assert!(f.system.begin_viewport_gesture(f.layout, now));
            let (mut grabbed, _) = f.system.presentation(f.layout).unwrap();
            assert!((grabbed.rendered_offset() - visible).abs() < 1e-8);
            assert_eq!(grabbed.offset(), edge);
            assert_eq!(f.system.gesture_overscroll(f.layout), 0.0);
            grabbed.update(0.0, Duration::ZERO);
            assert!((grabbed.rendered_offset() - visible).abs() < 1e-8);
            grabbed.update(-direction * 0.01, Duration::from_millis(10));
            assert!((grabbed.rendered_offset() - edge).abs() < (visible - edge).abs());
            f.system.commit_presented_viewport(f.layout, &grabbed.snapshot(now));
            assert_eq!(f.system.gesture_overscroll(f.layout), 0.0);
            grabbed.update(direction * 0.21, Duration::from_millis(20));
            f.system.commit_presented_viewport(f.layout, &grabbed.snapshot(now));
            assert!((f.system.gesture_overscroll(f.layout) - direction * 0.2).abs() < 1e-8);
            grabbed.update(-direction * 0.7, Duration::from_millis(30));
            let return_distance = (grabbed.offset() - edge).abs() + 200.0;
            grabbed.update(direction * return_distance / 1000.0, Duration::from_millis(40));
            f.system.commit_presented_viewport(f.layout, &grabbed.snapshot(now));
            assert!((f.system.gesture_overscroll(f.layout) - direction * 0.2).abs() < 1e-8);
            f.system.cancel_viewport_gesture(f.layout);
            let (cancelled, _) = f.system.presentation(f.layout).unwrap();
            assert_eq!(cancelled.rendered_offset(), cancelled.offset());
            assert_eq!(f.system.gesture_overscroll(f.layout), 0.0);
        }
    }

    #[test]
    fn bounds_retarget_preserves_presented_position_and_velocity() {
        let mut f = Fixture::new(4);
        let state = &mut f.system.layouts[f.layout];
        let start = Instant::now();
        let mut spring = CameraSpring::new(100.0, 1000.0, 200.0, start);
        let sampled = start + Duration::from_millis(30);
        assert!(!spring.sample(sampled, 2.0));
        let position = spring.current;
        let (_, velocity) = spring.position_velocity(sampled);
        state.viewport = Viewport::Animation(spring);
        state.geometry.as_mut().unwrap().bounds = (0.0, 300.0);
        state.reconcile_camera_bounds();
        let Viewport::Animation(spring) = &state.viewport else {
            panic!("spring");
        };
        assert_eq!(spring.target, 300.0);
        assert_eq!(spring.current, position);
        assert!((spring.velocity - velocity).abs() < 1e-8);
        assert_eq!(spring.position_velocity(sampled), (position, velocity));
    }

    #[test]
    fn shrinking_bounds_animates_back_from_the_previous_position() {
        let f = Fixture::new(4);
        let (mut presentation, _) = f.system.presentation(f.layout).unwrap();
        let start = Instant::now();
        presentation.bounds = (0.0, 300.0);
        presentation.viewport = Viewport::Static(700.0);
        presentation.retarget(700.0, 0.0, start, Duration::from_millis(300));
        // Closing a column leaves the displayed camera outside the new bounds.
        if let Viewport::Animation(spring) = &mut presentation.viewport {
            spring.target = 300.0;
        }
        assert_eq!(presentation.position_velocity(start).0, 700.0);
        assert!(presentation.sample(start + Duration::from_millis(16), 2.0));
        assert!(presentation.offset() > 300.0 && presentation.offset() < 700.0);
        assert!(!presentation.sample(start + Duration::from_secs(2), 2.0));
        assert_eq!(presentation.offset(), 300.0);
    }

    #[test]
    fn spring_finishes_at_pixel_precision_and_snaps_to_exact_target() {
        for scale in [1.0, 2.0] {
            let f = Fixture::new(4);
            let (mut p, _) = f.system.presentation(f.layout).unwrap();
            let start = Instant::now();
            p.viewport = Viewport::Static(700.0);
            p.retarget(100.0, 250.0, start, Duration::from_millis(300));
            let mut finished = None;
            for tick in 1..120 {
                let now = start + Duration::from_secs_f64(tick as f64 / 120.0);
                let (position, velocity) = p.position_velocity(now);
                if !p.sample(now, scale) {
                    assert!((position - 700.0).abs() * scale <= 0.25);
                    assert!(velocity.abs() / 40.0 * scale <= 0.25);
                    assert_eq!(p.offset(), 700.0);
                    finished = Some(tick);
                    break;
                }
            }
            assert!(
                finished.is_some_and(|tick| tick < 60),
                "no invisible one-second spring tail"
            );
        }
    }

    #[test]
    fn viewport_presentation_aligns_to_physical_pixels_without_changing_sizes() {
        let f = Fixture::new(4);
        let (mut p, frames) = f.system.presentation(f.layout).unwrap();
        p.viewport = Viewport::Static(0.6);
        let (_, world, fixed) = frames[0];
        let retina = p.frame_at_offset(world, fixed, 2.0, p.offset());
        assert_eq!(retina.origin.x.fract().abs(), 0.5);
        assert_eq!(retina.size, world.size);
        assert_eq!(
            p.frame_at_offset(world, fixed, 1.0, p.offset()).origin.x.fract(),
            0.0
        );
    }

    #[test]
    fn structural_and_environmental_changes_preserve_release_but_clones_are_static() {
        for edit in [0, 1, 2, 3, 4] {
            let mut f = Fixture::new(4);
            f.system.begin_viewport_gesture(f.layout, Instant::now());
            f.system.update_viewport_gesture(f.layout, 200.0, Duration::from_millis(10));
            f.system
                .end_viewport_gesture(f.layout, Duration::from_millis(210), true)
                .unwrap();
            match edit {
                0 => f.system.remove_window(wid(4)),
                1 => {
                    f.gaps.outer.left = 30.0;
                    f.prepare();
                }
                3 => f.system.remove_window(
                    f.system.layouts[f.layout].selected(&f.system.inactive).unwrap(),
                ),
                4 => f.system.add_window_after_selection(f.layout, wid(5)),
                _ => {
                    f.layout = f.system.clone_layout(f.layout);
                }
            }
            let frames = f.frames();
            let (mut p, _) = f.system.presentation(f.layout).unwrap();
            if edit <= 1 {
                assert!(p.animated(), "non-focus edits preserve release");
            }
            if edit == 2 {
                assert!(!p.animated(), "clones remain static");
            }
            assert!(
                !p.sample(Instant::now() + Duration::from_secs(1), 1.0),
                "edit {edit} must settle"
            );
            f.system.commit_presented_viewport(f.layout, &p.snapshot(Instant::now()));
            if edit == 2 {
                assert_eq!(f.frames(), frames);
            }
            let state = &f.system.layouts[f.layout];
            let g = state.geometry.as_ref().unwrap();
            assert!(
                matches!(state.viewport, Viewport::Static(x) if (g.bounds.0..=g.bounds.1).contains(&x))
            );
        }
    }
    #[test]
    fn saving_interactive_camera_restores_current_static_position() {
        for released in [false, true] {
            let mut f = Fixture::new(4);
            f.system.begin_viewport_gesture(f.layout, Instant::now());
            f.system.update_viewport_gesture(f.layout, 200.0, Duration::from_millis(10));
            if released {
                f.system
                    .end_viewport_gesture(f.layout, Duration::from_millis(210), true)
                    .unwrap();
            }
            let snapshot = serde_json::to_string(&f.system).unwrap();
            let settings = f.system.settings.clone();
            f.system = serde_json::from_str(&snapshot).unwrap();
            f.system.update_settings(&settings);
            f.prepare();
            assert_eq!(f.system.layouts[f.layout].viewport.offset(), 200.0);
            assert!(matches!(
                f.system.layouts[f.layout].viewport,
                Viewport::Static(_)
            ));
        }
    }
}
