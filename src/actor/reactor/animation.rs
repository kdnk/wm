// Modified by kdnk for wm on 2026-11-15. Original attribution is preserved in LICENSE.
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use parking_lot::Mutex;
use tracing::{debug, trace};

use super::TransactionId;
use crate::actor::app::{AppThreadHandle, FrameMode, FrameSource, Request, WindowId, pid_t};
use crate::actor::gesture::{Context, Control};
use crate::actor::reactor::Reactor;
use crate::actor::scrolling_preview::{
    Backing, Publisher, Slice, WidthPlan, WidthTicket, WidthTile,
};
use crate::common::collections::{HashMap, HashSet};
use crate::layout_engine::systems::scrolling::{PresentedViewport, ViewportPresentation};
use crate::layout_engine::{LayoutId, LayoutSystem, LayoutSystemKind, VirtualWorkspaceId};
use crate::model::hidden_window_placement::{ScrollingDisplayBounds, TilePreview};
use crate::model::tx_store::WindowTxStore;
use crate::sys::display_link::DisplayLink;
use crate::sys::geometry::{CGRectExt, Round, SameAs};
use crate::sys::power;
use crate::sys::screen::SpaceId;
use crate::sys::window_server::WindowServerId;

#[derive(Debug)]
pub struct AnimationSender {
    tx: Sender<Message>,
    control: Arc<Mutex<PresenterControl>>,
}
impl AnimationSender {
    pub fn channel() -> (Self, AnimationReceiver) {
        let (tx, commands) = crossbeam_channel::unbounded();
        let control = Arc::default();
        (
            Self {
                tx,
                control: Arc::clone(&control),
            },
            AnimationReceiver { commands, control },
        )
    }

    pub fn send(&self, message: Message) -> Result<(), crossbeam_channel::SendError<Message>> {
        self.tx.send(message)
    }

    pub fn cancel(&self, windows: Vec<WindowId>) -> Vec<(WindowId, CGRect)> {
        let mut control = self.control.lock();
        let frames = windows
            .iter()
            .filter_map(|wid| {
                let (handle, frame) = control.frames.remove(wid)?;
                handle.cancel_window_animation(*wid);
                Some((*wid, frame))
            })
            .collect();
        control.cancelled.extend(windows.iter().copied());
        let _ = self.send(Message::Stop(windows));
        frames
    }
}

#[derive(Debug, Default)]
struct PresenterControl {
    frames: HashMap<WindowId, (AppThreadHandle, CGRect)>,
    cancelled: HashSet<WindowId>,
}
impl PresenterControl {
    fn frame(&self, wid: WindowId, fallback: CGRect) -> CGRect {
        self.frames.get(&wid).map_or(fallback, |(_, frame)| *frame)
    }
}

pub struct AnimationReceiver {
    pub(super) commands: Receiver<Message>,
    control: Arc<Mutex<PresenterControl>>,
}

#[derive(Debug)]
pub enum Message {
    Replace(Animation),
    SkipToEnd(Animation),
    Stop(Vec<WindowId>),
    Camera(Box<CameraAnimation>),
    StopCamera(SpaceId),
    Settle,
    Displays(Vec<u32>),
}

#[derive(Debug, Default)]
pub struct AnimationManager {
    motions: Vec<Motion>,
    frames: FrameBatch,
}

/// Display scheduling, cancellation and retirement are shared by both motion
/// policies. A display may present a viewport alongside unrelated transitions.
#[derive(Debug)]
enum Motion {
    Transition(ActiveAnimation),
    Viewport(CameraAnimation),
}

type Frame = (WindowId, CGRect, bool, TransactionId, FrameSource);

/// Reusable presenter-local batches: all motions on a display publish through
/// one lock/wake per application, and terminal leases follow that publication.
#[derive(Debug, Default)]
struct FrameBatch {
    apps: HashMap<(pid_t, bool), (AppThreadHandle, Vec<Frame>)>,
    width_placements: Vec<WidthTicket>,
}
impl FrameBatch {
    fn extend(
        &mut self,
        handle: &AppThreadHandle,
        pid: pid_t,
        frames: impl Iterator<Item = Frame>,
    ) {
        if !handle.can_write_frames() {
            return;
        }
        let (actor, pending) = self
            .apps
            .entry((pid, handle.constrains_scrolling()))
            .or_insert_with(|| (handle.clone(), Vec::new()));
        if !actor.same_actor(handle) || !actor.can_write_frames() {
            *actor = handle.clone();
        }
        pending.extend(frames);
    }

    fn flush(&mut self) {
        for (handle, frames) in self.apps.values_mut() {
            if !frames.is_empty() {
                handle.send_interactive_frames(frames.drain(..));
            }
        }
        for ticket in self.width_placements.drain(..) {
            ticket.placed();
        }
    }
}

struct DisplayPresenter {
    manager: AnimationManager,
    link: DisplayLink,
    fallback_deadline: Instant,
}

#[derive(Debug, Clone, Copy)]
enum FrameCadence {
    DisplayLinked,
    Capped { interval: Duration, next: Instant },
}

impl FrameCadence {
    fn new(fps: f64, now: Instant) -> Self {
        if fps == 0.0 {
            Self::DisplayLinked
        } else {
            let interval = Duration::from_secs_f64(1.0 / fps);
            Self::Capped { interval, next: now + interval }
        }
    }

    fn reset(&mut self, now: Instant) {
        if let Self::Capped { interval, next } = self {
            *next = now + *interval;
        }
    }

    fn retarget(&mut self, previous: Option<Self>, now: Instant) {
        match (*self, previous) {
            (Self::Capped { interval, .. }, Some(Self::Capped { interval: old, next }))
                if interval == old =>
            {
                *self = Self::Capped { interval, next };
            }
            _ => self.reset(now),
        }
    }

    fn delay(&self) -> Duration {
        match self {
            Self::DisplayLinked => Duration::from_secs_f64(1.0 / 60.0),
            Self::Capped { interval, .. } => *interval,
        }
    }

    fn wait(&mut self, now: Instant, force: bool) -> Option<Duration> {
        let Self::Capped { interval, next } = self else {
            return None;
        };
        if now + Duration::from_micros(1) < *next {
            if !force {
                return Some(*next - now);
            }
            *next = now + *interval;
            return None;
        }
        let missed = now.saturating_duration_since(*next).as_nanos() / interval.as_nanos();
        *next += interval.mul_f64((missed + 1) as f64);
        None
    }
}

#[derive(Debug)]
struct ActiveAnimation {
    animation: Animation,
    started: Instant,
    progress: f64,
    ended: bool,
}

#[derive(Debug)]
pub struct Animation {
    cadence: FrameCadence,
    duration: Duration,
    display: u32,
    scale: f64,
    windows: Vec<PresentedWindow>,
    handled_windows: Vec<WindowId>,
}

#[derive(Clone, Debug)]
pub(super) struct CameraIdentity {
    pub space: SpaceId,
    pub workspace: VirtualWorkspaceId,
    pub layout: LayoutId,
}

#[derive(Debug)]
pub(super) struct ViewportHandle {
    pub identity: CameraIdentity,
    // Headless execution uses the same renderer without a presenter thread.
    pub state: Arc<Mutex<PresentedCamera>>,
    windows: Vec<WindowId>,
    pub headless: Option<CameraAnimation>,
    hover: HoverPolicy,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum HoverPolicy {
    #[default]
    FollowPointer,
    HoldUntilSettled,
}

#[derive(Debug)]
pub(super) struct PresentedCamera {
    viewport: PresentedViewport,
    gesture: Option<(f64, Duration)>,
    active: bool,
    stopped: bool,
}

#[derive(Debug)]
enum WidthTransition {
    AwaitingCover {
        ticket: WidthTicket,
        plan: Arc<WidthPlan>,
        deadline: Instant,
    },
    AtEndpoint(WidthTicket),
}

impl WidthTransition {
    fn ticket(&self) -> &WidthTicket {
        match self {
            Self::AwaitingCover { ticket, .. } | Self::AtEndpoint(ticket) => ticket,
        }
    }
}

#[derive(Debug)]
pub struct CameraAnimation {
    pub(super) presentation: ViewportPresentation,
    windows: Vec<PresentedWindow>,
    resize_backing: Option<HashMap<WindowId, Backing>>,
    width_transition: Option<WidthTransition>,
    geometry_started: Instant,
    geometry_progress: f64,
    duration: Duration,
    pub(super) gesture: Option<(Context, Control, f64, Duration)>,
    pub(super) active: bool,
    identity: CameraIdentity,
    events: Option<super::Sender>,
    preview: Option<Publisher>,
    state: Arc<Mutex<PresentedCamera>>,
    display: u32,
    animate: bool,
    scale: f64,
    store: WindowTxStore,
    cadence: FrameCadence,
    bound: Option<super::managers::ScrollingDisplayBounds>,
}

#[derive(Debug)]
struct PresentedWindow {
    parent_offset: Option<(WindowId, f64)>,
    handle: AppThreadHandle,
    wid: WindowId,
    wsid: Option<WindowServerId>,
    // Transitions interpolate from/to screen frames. Viewport motion translates
    // the prepared world frame in `to`; `frame` is always the last publication.
    from: CGRect,
    to: CGRect,
    frame: CGRect,
    motion: Option<FrameSpring>,
    velocity: FrameVelocity,
    txid: TransactionId,
    fixed: bool,
    leased: bool,
    announced: bool,
}

#[derive(Clone, Copy)]
enum Sample<'a> {
    Transition {
        progress: f64,
        duration: Duration,
    },
    Viewport {
        presentation: &'a ViewportPresentation,
        offset: f64,
        scale: f64,
        bound: Option<super::managers::ScrollingDisplayBounds>,
        progress: f64,
        duration: Duration,
        camera_velocity: f64,
        in_motion: bool,
    },
}

impl PresentedWindow {
    fn begin(&mut self) {
        if !std::mem::replace(&mut self.leased, true) {
            let _ = self.handle.send(Request::BeginWindowAnimation(self.wid, Default::default()));
        }
    }

    fn end(&mut self) {
        if std::mem::replace(&mut self.leased, false) {
            let _ = self.handle.send(Request::EndWindowAnimation(self.wid, Default::default()));
        }
    }

    fn cancel(&mut self, store: Option<&WindowTxStore>) {
        self.leased = false;
        self.handle.cancel_window_animation(self.wid);
        if let Some(store) = store
            && let Some(wsid) = self.wsid
        {
            store.clear_target_if_current(&wsid, self.txid);
        }
    }

    fn sample(&mut self, sample: Sample<'_>, previews: Option<&mut Vec<Slice>>) -> Option<Frame> {
        let (frame, set_size, source, force) = match sample {
            Sample::Transition { progress, duration } => {
                let spring = self.motion.unwrap_or_else(|| {
                    FrameSpring::new(self.from, self.to, FrameVelocity::default())
                });
                let (frame, mut velocity) = spring.sample(progress, duration);
                let frame = positive_size(frame, &mut velocity);
                self.velocity = velocity;
                let set_size = frame.size != self.frame.size || progress == 1.0;
                (frame, set_size, FrameSource::Ordinary, progress == 1.0)
            }
            Sample::Viewport {
                presentation,
                offset,
                scale,
                bound,
                progress,
                duration,
                camera_velocity,
                in_motion,
            } => {
                if self.fixed && self.announced && self.motion.is_none() {
                    return None;
                }
                let mut frame = if self.fixed {
                    presentation.frame_at_offset(self.to, true, scale, offset)
                } else {
                    presentation.logical_frame_at_offset(self.to, scale, offset)
                };
                let mut velocity = FrameVelocity::default();
                if !self.fixed {
                    velocity.origin.x = -camera_velocity;
                }
                let had_motion = self.motion.is_some();
                if let Some(spring) = self.motion {
                    let (residual, residual_velocity) = spring.sample(progress, duration);
                    frame = add_frame(frame, residual);
                    velocity = velocity.add(residual_velocity);
                    if progress == 1.0 {
                        self.motion = None;
                    }
                }
                let frame = positive_size(frame, &mut velocity);
                if !self.fixed
                    && let (Some(previews), Some(bounds), Some(wsid)) = (previews, bound, self.wsid)
                {
                    previews.extend(preview_slice(self.wid, wsid, frame, bounds, scale, in_motion));
                }
                let frame = if self.fixed {
                    frame
                } else {
                    presentation.park_frame(frame)
                };
                let constrained =
                    bound.map_or(frame, |bounds| bounds.for_motion(self.frame).place_tile(frame));
                if constrained.origin.x != frame.origin.x {
                    velocity.origin.x = 0.0;
                }
                if constrained.origin.y != frame.origin.y {
                    velocity.origin.y = 0.0;
                }
                self.velocity = velocity;
                (
                    constrained,
                    constrained.size != self.frame.size,
                    FrameSource::Viewport,
                    !self.announced || progress == 1.0 && had_motion,
                )
            }
        };
        let changed = frame != self.frame || force;
        self.frame = frame;
        self.announced = true;
        changed.then_some((self.wid, frame, set_size, self.txid, source))
    }
}

fn preview_slice(
    wid: WindowId,
    wsid: WindowServerId,
    frame: CGRect,
    bounds: ScrollingDisplayBounds,
    scale: f64,
    in_motion: bool,
) -> Option<Slice> {
    let clip = match bounds.tile_preview(frame)? {
        TilePreview::Warm => None,
        TilePreview::Visible(clip) => Some(clip),
    };
    Some(Slice {
        wid,
        wsid,
        screen: bounds.screen,
        frame,
        backing: Some(Backing::whole(frame)),
        clip,
        scale,
        in_motion,
    })
}

fn stage_windows(
    windows: &mut [PresentedWindow],
    sample: Sample<'_>,
    frames: &mut FrameBatch,
    mut previews: Option<&mut Vec<Slice>>,
) {
    let bounds = match sample {
        Sample::Viewport { bound, .. } => bound,
        Sample::Transition { .. } => None,
    };
    let first_dialog = windows.partition_point(|w| w.parent_offset.is_none());
    let (owners, dialogs) = windows.split_at_mut(first_dialog);
    for group in owners.chunk_by_mut(|a, b| {
        a.wid.pid == b.wid.pid && a.handle.constrains_scrolling() == b.handle.constrains_scrolling()
    }) {
        let handle = group[0].handle.clone();
        frames.extend(
            &handle,
            group[0].wid.pid,
            group
                .iter_mut()
                .filter_map(|window| window.sample(sample, previews.as_deref_mut())),
        );
    }
    for dialog in dialogs {
        let Some((parent, offset)) = dialog.parent_offset else {
            continue;
        };
        let Some(owner) = owners.iter().find(|w| w.wid == parent) else {
            continue;
        };
        let x = bounds.map_or(owner.frame.origin.x + offset, |bounds| {
            bounds.dialog_x(owner.frame, dialog.frame.size.width, offset)
        });
        if x != dialog.frame.origin.x {
            dialog.frame.origin.x = x;
            frames.extend(
                &dialog.handle,
                dialog.wid.pid,
                std::iter::once((
                    dialog.wid,
                    dialog.frame,
                    false,
                    dialog.txid,
                    FrameSource::DialogPosition,
                )),
            );
        }
    }
}

impl CameraAnimation {
    fn native_viewport_motion(&self, now: Instant) -> (f64, f64) {
        self.presentation.constrain_native_motion(
            self.presentation.rendered_offset(),
            self.presentation.position_velocity(now).1,
        )
    }

    pub(super) fn sample(&mut self, now: Instant) {
        let mut frames = FrameBatch::default();
        self.sample_into(now, &mut frames);
        frames.flush();
        if !self.active {
            self.end();
        }
    }

    fn cancel_width(&mut self) {
        if let Some(transition) = self.width_transition.take() {
            transition.ticket().cancel();
        }
    }

    fn settle(&mut self, now: Instant, frames: &mut FrameBatch) {
        self.cancel_width();
        self.finish_geometry();
        self.sample_into(now, frames);
    }

    fn finish_geometry(&mut self) {
        self.presentation.finish();
        self.animate = false;
        for window in &mut self.windows {
            window.motion = None;
            window.velocity = FrameVelocity::default();
        }
    }

    fn sample_into(&mut self, now: Instant, frames: &mut FrameBatch) {
        if self.state.lock().stopped {
            self.stop();
        }
        if !self.active {
            return;
        }
        if let Some(width) = self.width_transition.take() {
            match width {
                WidthTransition::AwaitingCover { ticket, plan, deadline } => {
                    if let Some(stage) = ticket.requested_stage() {
                        for window in &mut self.windows {
                            let Some(tile) = stage.tiles.iter().find(|tile| tile.wid == window.wid)
                            else {
                                continue;
                            };
                            if tile.native_to == window.frame {
                                continue;
                            }
                            let resize = tile.native_to.size != window.frame.size;
                            window.frame = tile.native_to;
                            frames.extend(
                                &window.handle,
                                window.wid.pid,
                                std::iter::once((
                                    window.wid,
                                    window.frame,
                                    resize,
                                    window.txid,
                                    FrameSource::Viewport,
                                )),
                            );
                        }
                        frames.width_placements.push(ticket.clone());
                        self.width_transition = Some(WidthTransition::AwaitingCover {
                            ticket,
                            plan,
                            deadline: now + Duration::from_millis(160),
                        });
                        return;
                    }
                    if now < deadline && (!ticket.ready_to_place() || ticket.is_sampling()) {
                        self.width_transition =
                            Some(WidthTransition::AwaitingCover { ticket, plan, deadline });
                        return;
                    }
                    if ticket.is_sampling() {
                        ticket.stage_complete();
                    }
                    let timed_out = now >= deadline && ticket.time_out(now);
                    if timed_out || (ticket.is_finished() && !ticket.is_cancelled()) {
                        let (offset, velocity) = self.native_viewport_motion(self.geometry_started);
                        self.presentation.retarget(offset, velocity, now, self.duration);
                        self.geometry_started = now;
                        self.sample_geometry(now, frames);
                        self.publish_state(now);
                        return;
                    }
                    self.resize_backing = None;
                    self.finish_geometry();
                    self.sample_geometry(now, frames);
                    frames.width_placements.push(ticket.clone());
                    if !ticket.is_finished() {
                        self.width_transition = Some(WidthTransition::AtEndpoint(ticket));
                        self.active = true;
                    }
                }
                WidthTransition::AtEndpoint(ticket) => {
                    if now.saturating_duration_since(self.geometry_started)
                        > self.duration + Duration::from_secs(1)
                    {
                        ticket.cancel();
                    }
                    self.active = !ticket.is_finished();
                    if self.active {
                        self.width_transition = Some(WidthTransition::AtEndpoint(ticket));
                    }
                }
            }
            self.publish_state(now);
            return;
        }
        self.sample_geometry(now, frames);
        self.publish_state(now);
    }

    fn sample_geometry(&mut self, now: Instant, frames: &mut FrameBatch) {
        let scale = self.scale;
        if let Some((context, control, total, time)) = &mut self.gesture {
            if !control.valid(context.epoch) {
                if let Some(preview) = &self.preview {
                    preview.clear(self.identity.space);
                }
                self.stop();
                return;
            }
            if let Some(motion) = control.latest(context.session)
                && motion.timestamp > *time
            {
                self.presentation.update(motion.total_x - *total, motion.timestamp);
                *total = motion.total_x;
                *time = motion.timestamp;
            }
        }
        let ongoing = self.presentation.sample(now, scale);
        let progress = if self.duration.is_zero() {
            1.0
        } else {
            (now.saturating_duration_since(self.geometry_started).as_secs_f64()
                / self.duration.as_secs_f64())
            .clamp(0.0, 1.0)
        };
        let progress = progress.max(self.geometry_progress);
        let progress = if self
            .windows
            .iter()
            .filter_map(|window| window.motion)
            .all(|spring| spring.settled(progress, self.duration, scale))
        {
            1.0
        } else {
            progress
        };
        self.geometry_progress = progress;
        let (offset, camera_velocity) = self.native_viewport_motion(now);
        let mut slices = Vec::new();
        stage_windows(
            &mut self.windows,
            Sample::Viewport {
                presentation: &self.presentation,
                offset,
                scale,
                bound: self.bound,
                progress,
                duration: self.duration,
                camera_velocity,
                in_motion: ongoing || progress < 1.0,
            },
            frames,
            self.preview.as_ref().map(|_| &mut slices),
        );
        if let Some(preview) = &self.preview {
            if let Some(backing) = &self.resize_backing {
                for slice in &mut slices {
                    slice.backing = backing.get(&slice.wid).copied();
                }
            }
            preview.set(self.identity.space, slices);
        }
        self.active = ongoing || self.windows.iter().any(|window| window.motion.is_some());
    }

    fn publish_state(&self, now: Instant) {
        let mut state = self.state.lock();
        state.viewport = self.presentation.snapshot(now);
        state.gesture = self.gesture.as_ref().map(|(_, _, total, time)| (*total, *time));
        state.active = self.active;
    }

    fn replace(&mut self, mut previous: Option<Self>) -> bool {
        if let Some(old) = &mut previous
            && (old.identity.workspace, old.identity.layout)
                != (self.identity.workspace, self.identity.layout)
        {
            old.stop();
            previous = None;
        }
        if let Some(old) = &mut previous
            && old.width_transition.is_some()
            && self.animate
            && self.gesture.is_none()
            && !self.presentation.gesturing()
            && self.preview.is_some()
            && self.display == old.display
            && self.scale == old.scale
            && self.bound.map(|b| b.screen) == old.bound.map(|b| b.screen)
            && self.windows.len() == old.windows.len()
            && self.windows.iter().all(|next| {
                old.windows.iter().any(|w| {
                    w.wid == next.wid
                        && w.wsid == next.wsid
                        && w.fixed == next.fixed
                        && self.presentation.target_frame(next.to, next.fixed, self.scale)
                            == old.presentation.target_frame(w.to, w.fixed, old.scale)
                })
            })
        {
            std::mem::swap(&mut self.state, &mut old.state);
            std::mem::swap(self, old);
            self.publish_state(Instant::now());
            return false;
        }
        let previous_cadence = previous.as_ref().map(|old| old.cadence);
        let now = Instant::now();
        let moving_viewport = self.presentation.gesturing()
            || self.presentation.animated()
            || self.presentation.target() != self.presentation.offset();
        if self.animate && self.gesture.is_none() && !self.presentation.animated() {
            let (from, velocity) = if let Some(old) = &previous {
                let (from, velocity) =
                    old.native_viewport_motion(old.state.lock().viewport.timestamp);
                // Continue in the semantic viewport's rebased coordinates.
                (
                    from + self.presentation.rebase_since(&old.presentation),
                    velocity,
                )
            } else {
                // Native frames can be clamped after parking. The viewport
                // retains its own starting position when a target changes.
                (
                    self.presentation.previous_offset().unwrap_or(self.presentation.offset()),
                    0.0,
                )
            };
            self.presentation.retarget(from, velocity, now, self.duration);
        }
        self.geometry_started = now;
        self.geometry_progress = 0.0;
        self.cadence.retarget(previous_cadence, now);
        let (offset, camera_velocity) = self.native_viewport_motion(now);
        for window in &mut self.windows {
            let prior = previous.as_ref().and_then(|camera| {
                camera.windows.iter().find(|w| w.wid == window.wid).map(|w| (camera, w))
            });
            if let Some((_, old)) = prior {
                window.frame = old.frame;
                window.velocity = old.velocity;
                window.leased = old.leased;
            }
            window.motion = None;
            if self.animate && window.parent_offset.is_none() {
                let base =
                    self.presentation.frame_at_offset(window.to, window.fixed, self.scale, offset);
                let mut velocity = window.velocity;
                if !window.fixed {
                    velocity.origin.x += camera_velocity;
                }
                let mut residual = subtract_frame(window.frame, base);
                let parked = self
                    .bound
                    .is_some_and(|bounds| bounds.is_parked_at_only_free_edge(window.frame));
                if !window.fixed {
                    // Native parking and camera movement never change a tile's position in the strip.
                    let target = self.presentation.strip_frame(window.to);
                    let logical =
                        self.presentation.logical_frame_at_offset(window.to, self.scale, offset);
                    if let Some((camera, old)) = prior
                        && !old.fixed
                    {
                        let (geometry, speed) =
                            old.motion.map_or((CGRect::ZERO, FrameVelocity::default()), |spring| {
                                spring.sample(camera.geometry_progress, camera.duration)
                            });
                        residual.origin.x = camera.presentation.strip_frame(old.to).origin.x
                            - target.origin.x
                            + geometry.origin.x;
                        velocity.origin.x = speed.origin.x;
                    } else if prior.is_none()
                        && let Some(previous) = self
                            .presentation
                            .previous_strip_frame(window.wid, window.to)
                            .filter(|previous| {
                                moving_viewport || *previous != target || logical != base
                            })
                    {
                        residual = subtract_frame(previous, target);
                        velocity = FrameVelocity::default();
                    } else if parked || (prior.is_none() && moving_viewport) {
                        residual.origin.x = 0.;
                        velocity.origin.x = 0.;
                    } else {
                        residual.origin.x = window.frame.origin.x - logical.origin.x;
                    }
                }
                if !residual.same_as(CGRect::ZERO) || !velocity.is_zero() {
                    window.motion = Some(FrameSpring::new(residual, CGRect::ZERO, velocity));
                }
            }
        }
        let pending = previous.as_ref().filter(|old| {
            matches!(&old.width_transition, Some(WidthTransition::AwaitingCover { ticket, .. }) if !ticket.is_finished())
        });
        self.resize_backing = self.width_resize_backing(offset, pending);
        let continuing_native_width = previous.as_ref().is_some_and(|old| {
            old.active && old.resize_backing.is_some() && old.width_transition.is_none()
        });
        let capture_timed_out = self.resize_backing.is_some()
            && self
                .preview
                .as_ref()
                .is_some_and(|preview| preview.continue_after_timeout(self.identity.space, now));
        if !capture_timed_out
            && !continuing_native_width
            && let Some(plan) = self.width_plan(offset, pending)
            && let Some(preview) = &self.preview
        {
            let plan = Arc::new(plan);
            let deadline = match pending.and_then(|old| old.width_transition.as_ref()) {
                Some(WidthTransition::AwaitingCover { ticket, deadline, .. })
                    if !ticket.ready_to_place() =>
                {
                    *deadline
                }
                _ => now + Duration::from_millis(160),
            };
            if let Some(ticket) = preview.begin_width(self.identity.space, plan.clone()) {
                self.width_transition =
                    Some(WidthTransition::AwaitingCover { ticket, plan, deadline });
            }
        }
        if let Some(mut old) = previous {
            old.windows.retain(|old| !self.windows.iter().any(|new| new.wid == old.wid));
            old.stop();
        }
        true
    }

    fn width_endpoints(
        &self,
        w: &PresentedWindow,
        offset: f64,
        pending: Option<&Self>,
    ) -> (CGRect, CGRect) {
        let from = self.presentation.logical_frame_at_offset(w.to, self.scale, offset);
        let from = pending
            .and_then(|old| {
                let window = old.windows.iter().find(|window| window.wid == w.wid)?;
                Some(old.presentation.logical_frame_at_offset(
                    window.to,
                    old.scale,
                    old.presentation.target(),
                ))
            })
            .unwrap_or_else(|| w.motion.map_or(from, |spring| add_frame(from, spring.from)));
        let to =
            self.presentation
                .logical_frame_at_offset(w.to, self.scale, self.presentation.target());
        (from, to)
    }

    fn width_plan(&self, offset: f64, pending: Option<&Self>) -> Option<WidthPlan> {
        let bounds = self.bound?;
        if self.resize_backing.is_none()
            || self.duration.is_zero()
            || self.windows.iter().any(|w| w.fixed || w.parent_offset.is_some())
        {
            return None;
        }
        // Keep the original sources and their actual geometries until the first capture is visible.
        let initial = match pending.and_then(|old| old.width_transition.as_ref()) {
            Some(WidthTransition::AwaitingCover { ticket, plan, .. })
                if !ticket.ready_to_place() =>
            {
                Some(plan)
            }
            _ => None,
        };
        let mut tiles = Vec::new();
        for w in &self.windows {
            let (from, to) = self.width_endpoints(w, offset, pending);
            let original =
                initial.and_then(|plan| plan.tiles.iter().find(|tile| tile.wid == w.wid));
            if original.is_none()
                && from.intersection(&bounds.screen).is_empty()
                && to.intersection(&bounds.screen).is_empty()
            {
                continue;
            }
            let from = original.map_or(from, |tile| tile.from);
            let native_to = bounds.for_motion(w.frame).place_tile(self.presentation.park_frame(to));
            tiles.push(WidthTile {
                wid: w.wid,
                wsid: w.wsid?,
                from,
                to,
                native_to,
            });
        }
        (!tiles.is_empty()).then_some(WidthPlan {
            screen: bounds.screen,
            scale: self.scale,
            display: self.display,
            duration: self.duration,
            tiles,
        })
    }

    fn width_resize_backing(
        &self,
        offset: f64,
        pending: Option<&Self>,
    ) -> Option<HashMap<WindowId, Backing>> {
        let bounds = self.bound?;
        if !self.animate
            || self.preview.is_none()
            || self.gesture.is_some()
            || self.presentation.gesturing()
        {
            return None;
        }
        let windows = self.windows.iter().filter(|w| !w.fixed && w.parent_offset.is_none());
        let endpoints = |w: &PresentedWindow| self.width_endpoints(w, offset, pending);
        let mut resizing = windows.clone().filter(|w| {
            let (from, to) = endpoints(w);
            from.size.width != to.size.width
        });
        let selected = resizing.next()?;
        let (from, to) = endpoints(selected);
        let anchored = (from.min().x - to.min().x).abs() <= 1. / self.scale
            || (from.max().x - to.max().x).abs() <= 1. / self.scale;
        if !anchored
            || windows.clone().any(|w| {
                let (a, b) = endpoints(w);
                a.origin.y != b.origin.y || a.size.height != b.size.height
            })
            || resizing.any(|w| {
                let (a, b) = endpoints(w);
                a.origin.x != from.origin.x
                    || a.size.width != from.size.width
                    || b.origin.x != to.origin.x
                    || b.size.width != to.size.width
            })
        {
            return None;
        }
        // Native apps apply position and size independently. Back their gaps with one
        // coherent strip, using the narrow endpoint and cropping the wider tile into it.
        let growing = from.size.width < to.size.width;
        Some(
            windows
                .filter_map(|w| {
                    let (from, to) = endpoints(w);
                    let (narrow, wide) = if growing { (from, to) } else { (to, from) };
                    let tile = if narrow.size.width == wide.size.width {
                        Backing::whole(narrow)
                    } else {
                        Backing {
                            frame: wide,
                            crop: narrow.intersection(&wide),
                        }
                    };
                    (!tile.crop.intersection(&bounds.screen).is_empty()).then_some((w.wid, tile))
                })
                .collect(),
        )
    }

    fn begin(&mut self) {
        self.windows.sort_unstable_by_key(|w| (w.parent_offset.is_some(), w.wid.pid));
        for window in &mut self.windows {
            window.announced = false;
            window.txid = window.wsid.map_or_else(TransactionId::default, |wsid| {
                let txid = self.store.next_txid(wsid);
                if window.parent_offset.is_none()
                    && self.gesture.is_none()
                    && !self.presentation.gesturing()
                {
                    let frame = self.presentation.target_frame(window.to, window.fixed, self.scale);
                    let frame = self.bound.map_or(frame, |bounds| bounds.place_tile(frame));
                    self.store.insert(wsid, txid, frame);
                }
                txid
            });
            window.begin();
        }
    }

    fn cancel_windows(&mut self, windows: &[WindowId]) {
        if self.windows.iter().any(|w| windows.binary_search(&w.wid).is_ok()) {
            self.cancel_width();
        }
        self.windows.retain_mut(|window| {
            if windows.binary_search(&window.wid).is_ok() {
                window.cancel(Some(&self.store));
                false
            } else {
                true
            }
        });
        if self.windows.is_empty() {
            self.active = false;
        }
    }

    fn end(&mut self) {
        self.active = false;
        for window in &mut self.windows {
            window.end();
        }
    }

    pub(super) fn stop(&mut self) {
        self.cancel_width();
        if std::mem::replace(&mut self.active, false) {
            for window in &mut self.windows {
                window.cancel(Some(&self.store));
            }
        }
    }
}

impl Reactor {
    pub(super) fn presentations_hold_hover(&self) -> bool {
        self.presentations
            .values()
            .any(|camera| camera.hover == HoverPolicy::HoldUntilSettled)
    }

    pub(super) fn hold_hover_for_presentation(&mut self, space: SpaceId) {
        let Some(camera) = self.presentations.get_mut(&space) else {
            return;
        };
        if camera.hover == HoverPolicy::HoldUntilSettled {
            return;
        }
        camera.hover = HoverPolicy::HoldUntilSettled;
        self.pending_mouse_focus = None;
        if !self.mouse_raise_token.is_cancelled() {
            self.mouse_raise_token.cancel();
            let _ = self
                .communication_manager
                .raise_manager_tx
                .try_send(super::raise_manager::Event::MouseRaisesCancelled);
        }
        self.update_focus_follows_mouse_state();
    }

    fn finish_presentation_hover_hold(&mut self) {
        self.mouse_focus_warp_requested_at = Some(crate::sys::event::hid_event_timestamp_now());
        self.update_focus_follows_mouse_state();
    }

    pub(super) fn settle_motion(&mut self) {
        let now = Instant::now();
        let mut frames = FrameBatch::default();
        for camera in self.presentations.values_mut().filter_map(|p| p.headless.as_mut()) {
            camera.settle(now, &mut frames);
        }
        frames.flush();
        for camera in self.presentations.values_mut().filter_map(|p| p.headless.as_mut()) {
            if !camera.active {
                camera.end();
            }
        }
        if let Some(tx) = &self.animation_tx {
            let _ = tx.send(Message::Settle);
        }
        self.commit_presentations();
    }

    pub(super) fn cancel_window_presentations(&mut self, windows: Vec<WindowId>) {
        let windows = self.cancel_native_presentations(windows);
        if let Some(preview) = &self.preview_tx {
            preview.remove_windows(&windows);
        }
    }

    fn cancel_native_presentations(&mut self, mut windows: Vec<WindowId>) -> Vec<WindowId> {
        if windows.is_empty() {
            return windows;
        }
        let dialogs: Vec<_> = self
            .dialog_parents
            .iter()
            .filter_map(|(&dialog, parent)| windows.contains(&parent.window).then_some(dialog))
            .collect();
        windows.extend(dialogs);
        windows.sort_unstable();
        windows.dedup();
        let mut frames = Vec::new();
        for camera in self.presentations.values_mut() {
            if let Some(state) = &mut camera.headless {
                frames.extend(
                    state
                        .windows
                        .iter()
                        .filter(|w| windows.binary_search(&w.wid).is_ok())
                        .map(|w| (w.wid, w.frame)),
                );
                state.cancel_windows(&windows);
                state.publish_state(Instant::now());
            }
        }
        if let Some(tx) = &self.animation_tx {
            frames.extend(tx.cancel(windows.clone()));
        }
        for (wid, frame) in frames {
            if let Some(window) = self.state.windows.window_mut(wid) {
                window.frame_monotonic = frame;
                if let Some(wsid) = window.info.sys_id {
                    self.transaction_manager.clear_target_for_window(wsid);
                }
            }
        }
        self.commit_presentations();
        windows
    }

    pub(super) fn commit_presentations(&mut self) {
        if self.refreshes_blocked() {
            return;
        }
        let control = self.animation_tx.as_ref().map(|tx| tx.control.clone());
        let control = control.as_ref().map(|c| c.lock());
        let mut completed = Vec::new();
        for (space, camera) in &self.presentations {
            let state = camera.state.lock();
            let identity = &camera.identity;
            if let Some(ws) = self
                .layout_manager
                .layout_engine
                .workspaces_mut()
                .workspaces
                .get_mut(identity.workspace)
            {
                let LayoutSystemKind::Scrolling(system) = &mut ws.layout_system;
                system.commit_presented_viewport(identity.layout, &state.viewport);
            }
            for &wid in &camera.windows {
                let frame = if let Some(control) = &control {
                    control.frames.get(&wid).map(|(_, frame)| *frame)
                } else {
                    camera
                        .headless
                        .as_ref()
                        .and_then(|c| c.windows.iter().find(|w| w.wid == wid))
                        .map(|w| w.frame)
                };
                if let Some(frame) = frame
                    && let Some(model) = self.state.windows.window_mut(wid)
                {
                    model.frame_monotonic = frame;
                }
            }
            if let Some(session) = &mut self.viewport_gesture
                && session.workspace == identity.workspace
                && session.layout == identity.layout
                && let Some((total, time)) = state.gesture
            {
                session.applied = total;
                session.timestamp = time;
            }
            if !state.active {
                completed.push(*space);
            }
        }
        let mut released_hover = false;
        for space in completed {
            released_hover |= self
                .presentations
                .remove(&space)
                .is_some_and(|camera| camera.hover == HoverPolicy::HoldUntilSettled);
            if self
                .viewport_gesture
                .as_ref()
                .is_some_and(|s| s.released && s.context.space == space)
            {
                self.retire_viewport_session();
            }
        }
        drop(control);
        if released_hover {
            self.finish_presentation_hover_hold();
        }
    }

    pub(super) fn stop_camera(&mut self, space: SpaceId) {
        if let Some(mut camera) = self.presentations.remove(&space) {
            let held_hover = camera.hover == HoverPolicy::HoldUntilSettled;
            camera.state.lock().stopped = true;
            let frames = if let Some(headless) = &mut camera.headless {
                let frames = headless.windows.iter().map(|w| (w.wid, w.frame)).collect();
                headless.stop();
                frames
            } else if let Some(tx) = &self.animation_tx {
                tx.cancel(camera.windows)
            } else {
                Vec::new()
            };
            for (wid, frame) in frames {
                if let Some(window) = self.state.windows.window_mut(wid) {
                    window.frame_monotonic = frame;
                }
            }
            if let Some(tx) = &self.animation_tx {
                let _ = tx.send(Message::StopCamera(space));
            }
            if held_hover {
                self.finish_presentation_hover_hold();
            }
            self.publish_static_previews(space, self.drag_manager.externally_controlled_window);
        }
    }

    pub(super) fn retire_presentations(&mut self) {
        let invalid: Vec<_> = self.presentations.iter().filter_map(|(space, camera)| {
            let valid = self.layout_manager.layout_engine.workspaces().active_layout_for_space(*space)
                == Some((camera.identity.workspace, camera.identity.layout))
                && self.active_spaces.contains(space)
                && self.space_state.screen_by_space(*space).is_some()
                && self.layout_manager.layout_engine.workspaces().workspaces.get(camera.identity.workspace)
                    .is_some_and(|ws| matches!(&ws.layout_system, LayoutSystemKind::Scrolling(system) if system.contains_layout(camera.identity.layout)))
                && matches!(self.mission_control_manager.mission_control_state, super::MissionControlState::Inactive);
            (!valid).then_some(*space)
        }).collect();
        for space in invalid {
            self.stop_camera(space);
        }
        if let Some(preview) = &self.preview_tx {
            let visible = self
                .space_state
                .screens
                .iter()
                .filter_map(|s| s.space)
                .filter(|&space| self.previews_visible(space))
                .collect::<Vec<_>>();
            preview.retain_spaces(&visible);
        }
    }

    fn previews_visible(&self, space: SpaceId) -> bool {
        self.is_space_active(space)
            && !self.refreshes_blocked()
            && matches!(
                self.mission_control_manager.mission_control_state,
                super::MissionControlState::Inactive
            )
    }

    pub(super) fn publish_static_previews(&mut self, space: SpaceId, skip: Option<WindowId>) {
        let workspaces = self.layout_manager.layout_engine.workspaces_mut();
        if let Some((workspace, layout)) = workspaces.active_layout_for_space(space) {
            let LayoutSystemKind::Scrolling(system) = &mut workspaces[workspace].layout_system;
            system.record_static_strip(layout);
        }
        let Some(preview) = &self.preview_tx else { return };
        let slices = (|| {
            if !self.previews_visible(space) {
                return None;
            }
            let scale = self.space_state.screen_by_space(space)?.backing_scale;
            let bounds = scrolling_bounds(self, space)?;
            let workspaces = self.layout_manager.layout_engine.workspaces();
            let (workspace, layout) = workspaces.active_layout_for_space(space)?;
            let LayoutSystemKind::Scrolling(system) = &workspaces[workspace].layout_system;
            let (presentation, frames) = system.presentation(layout)?;
            if frames.iter().any(|(_, _, fixed)| *fixed) {
                return None;
            }
            Some(
                frames
                    .into_iter()
                    .filter_map(|(wid, frame, fixed)| {
                        if fixed || Some(wid) == skip {
                            return None;
                        }
                        let wsid = self.state.windows.window(wid)?.info.sys_id?;
                        preview_slice(
                            wid,
                            wsid,
                            presentation.logical_layout_frame(frame),
                            bounds,
                            scale,
                            false,
                        )
                    })
                    .collect(),
            )
        })()
        .unwrap_or_default();
        preview.set(space, slices);
    }

    pub(super) fn present_camera(
        &mut self,
        space: SpaceId,
        animate: bool,
        gesture: Option<(Context, Control, f64, Duration)>,
        skip: Option<WindowId>,
    ) -> Option<HashSet<WindowId>> {
        let animate = animate && !self.reduce_motion;
        if self.animation_tx.is_none() && gesture.is_none() && self.viewport_gesture.is_none() {
            return None;
        }
        let screen = self.space_state.screen_by_space(space)?;
        let display = screen.id.as_u32();
        let scale = screen.backing_scale;
        let screen_frames: Vec<_> =
            self.space_state.screens.iter().map(|screen| screen.frame).collect();
        let bound =
            super::managers::ScrollingDisplayBounds::for_screen(screen.frame, &screen_frames);
        let (workspace, layout) =
            self.layout_manager.layout_engine.workspaces().active_layout_for_space(space)?;
        let LayoutSystemKind::Scrolling(system) =
            &self.layout_manager.layout_engine.workspaces()[workspace].layout_system;
        let (mut presentation, frames) = system.presentation(layout)?;
        let preview = self.preview_tx.clone().filter(|p| {
            let show = self.previews_visible(space) && !frames.iter().any(|(_, _, fixed)| *fixed);
            if !show {
                p.clear(space);
            }
            show
        });
        let previous = self.presentations.remove(&space);
        let hover = previous.as_ref().map_or_else(Default::default, |camera| camera.hover);
        let previous = previous.and_then(|camera| camera.headless);
        let gesture = gesture.or_else(|| {
            self.viewport_gesture
                .as_ref()
                .filter(|s| {
                    presentation.gesturing()
                        && !s.released
                        && s.workspace == workspace
                        && s.layout == layout
                })
                .map(|s| (s.context.clone(), s.control.clone(), s.applied, s.timestamp))
        });
        let now = Instant::now();
        let control = self.animation_tx.as_ref().map(|tx| tx.control.lock());
        let mut windows: Vec<_> = frames
            .into_iter()
            .filter_map(|(wid, base_frame, fixed)| {
                if Some(wid) == skip {
                    return None;
                }
                let window = self.state.windows.window(wid)?;
                let app = self.app_manager.apps.get(&wid.pid)?;
                let frame = control.as_ref().map_or(window.frame_monotonic, |control| {
                    control.frame(wid, window.frame_monotonic)
                });
                Some(PresentedWindow {
                    parent_offset: None,
                    handle: app.handle.with_scrolling_bounds(bound),
                    wid,
                    wsid: window.info.sys_id,
                    from: window.frame_monotonic,
                    to: base_frame,
                    fixed,
                    announced: false,
                    leased: false,
                    frame,
                    motion: None,
                    velocity: FrameVelocity::default(),
                    txid: TransactionId::default(),
                })
            })
            .collect();
        if let Some(bounds) = bound
            && self.viewport_gesture.as_ref().is_some_and(|session| {
                session.context.space == space
                    && session.workspace == workspace
                    && session.layout == layout
                    && (presentation.gesturing() || (session.released && presentation.animated()))
            })
        {
            presentation.prepare_gesture_bounds(
                bounds,
                windows.iter().filter(|window| !window.fixed).map(|window| window.to),
                scale,
            );
        }
        for (&dialog, parent) in &self.dialog_parents {
            let Some(owner) = windows.iter().find(|w| w.wid == parent.window) else {
                continue;
            };
            let Some(state) = self.state.windows.window(dialog) else {
                continue;
            };
            if !self.can_move_dialog_with_parent(dialog) || Some(dialog) == skip {
                continue;
            }
            let frame = control
                .as_ref()
                .map_or(state.frame_monotonic, |c| c.frame(dialog, state.frame_monotonic));
            windows.push(PresentedWindow {
                parent_offset: Some((parent.window, parent.offset_x)),
                handle: owner.handle.with_scrolling_bounds(None),
                wid: dialog,
                wsid: state.info.sys_id,
                from: frame,
                to: frame,
                fixed: true,
                announced: false,
                leased: false,
                frame,
                motion: None,
                velocity: FrameVelocity::default(),
                txid: TransactionId::default(),
            });
        }
        drop(control);
        if !animate {
            presentation.finish();
        }
        let identity = CameraIdentity { space, workspace, layout };
        let state = Arc::new(Mutex::new(PresentedCamera {
            viewport: presentation.snapshot(now),
            gesture: None,
            active: true,
            stopped: false,
        }));
        let mut next = CameraAnimation {
            presentation,
            resize_backing: None,
            width_transition: None,
            geometry_started: Instant::now(),
            geometry_progress: 0.0,
            duration: Duration::from_secs_f64(self.config.settings.animation_duration),
            windows,
            gesture,
            active: true,
            identity: identity.clone(),
            events: self.communication_manager.events_tx.clone(),
            preview,
            state: state.clone(),
            display,
            animate,
            scale,
            store: self.transaction_manager.store.clone(),
            cadence: FrameCadence::new(self.config.settings.animation_fps, now),
            bound,
        };
        let previous_was_absent = previous.is_none();
        let begin = previous_was_absent || next.replace(previous);
        let windows = next.windows.iter().map(|w| w.wid).collect();
        let ids = next.windows.iter().map(|w| w.wid).collect();
        self.presentations.insert(space, ViewportHandle {
            identity,
            state,
            windows: ids,
            headless: None,
            hover,
        });
        if let Some(tx) = &self.animation_tx {
            let _ = tx.send(Message::Camera(Box::new(next)));
        } else {
            if previous_was_absent {
                next.replace(None);
            }
            if begin {
                next.begin();
            }
            next.sample(now);
            self.presentations.get_mut(&space).unwrap().headless = Some(next);
            self.commit_presentations();
        }
        Some(windows)
    }
}

fn scrolling_bounds(
    reactor: &Reactor,
    space: SpaceId,
) -> Option<super::managers::ScrollingDisplayBounds> {
    let screen = reactor.space_state.screen_by_space(space)?;
    let screens: Vec<_> = reactor.space_state.screens.iter().map(|s| s.frame).collect();
    super::managers::ScrollingDisplayBounds::for_screen(screen.frame, &screens)
}

impl AnimationManager {
    pub fn new() -> Self { Self::default() }

    /// One runner for all displays. Commands are semantic work; display wakes
    /// are bounded to one permit and each link retains only its newest timing.
    pub fn run(receiver: AnimationReceiver) {
        let AnimationReceiver { commands: rx, control } = receiver;
        let (wake, ticks) = crossbeam_channel::bounded(1);
        let mut displays: HashMap<u32, DisplayPresenter> = HashMap::default();
        loop {
            let deadline = displays
                .values()
                .filter(|d| d.manager.has_work())
                .map(|d| d.fallback_deadline)
                .min();
            let timeout =
                deadline.map_or(Duration::MAX, |t| t.saturating_duration_since(Instant::now()));
            crossbeam_channel::select! {
                recv(rx) -> message => {
                    let Ok(message) = message else { break };
                    match message {
                        Message::Displays(known) => {
                            displays.retain(|display, presenter| {
                                if known.contains(display) { return true; }
                                presenter.manager.stop_all();
                                false
                            });
                        }
                        Message::Settle => {
                            let mut shared = control.lock();
                            for d in displays.values_mut() {
                                d.manager.settle_and_publish(&mut shared);
                            }
                        }
                        Message::StopCamera(space) => {
                            for d in displays.values_mut() {
                                for motion in &mut d.manager.motions {
                                    if let Motion::Viewport(camera) = motion && camera.identity.space == space { camera.stop(); }
                                }
                                d.manager.retire();
                            }
                        }
                        Message::Stop(mut windows) => {
                            windows.sort_unstable();
                            for d in displays.values_mut() { d.manager.stop_windows(&windows); d.manager.retire(); }
                            let mut shared = control.lock();
                            for wid in &windows { shared.cancelled.remove(wid); shared.frames.remove(wid); }
                        }
                        mut message => {
                            let display = match &message {
                                Message::Replace(a) | Message::SkipToEnd(a) => a.display,
                                Message::Camera(c) => c.display,
                                Message::Stop(..) | Message::StopCamera(..) | Message::Displays(..) | Message::Settle => unreachable!(),
                            };
                            let entry = displays.entry(display).or_insert_with(|| DisplayPresenter {
                                manager: Self::new(), link: DisplayLink::for_display(display, wake.clone()),
                                fallback_deadline: Instant::now(),
                            });
                            let mut shared = control.lock();
                            let mut cancelled: Vec<_> = shared.cancelled.iter().copied().collect();
                            cancelled.sort_unstable();
                            entry.manager.stop_windows(&cancelled);
                            entry.manager.retire();
                            // A command queued before cancellation cannot resurrect its
                            // windows or replay an obsolete instant-layout target.
                            match &mut message {
                                Message::Replace(a) | Message::SkipToEnd(a) => a.windows.retain(|w| !shared.cancelled.contains(&w.wid)),
                                Message::Camera(c) => {
                                    c.windows.retain(|w| !shared.cancelled.contains(&w.wid));
                                    c.active = !c.windows.is_empty();
                                }
                                _ => unreachable!(),
                            }
                            entry.manager.handle_message(message);
                            entry.manager.publish_frames(&mut shared, true);
                            entry.manager.retire();
                            entry.link.set_paused(!entry.manager.has_work());
                            entry.fallback_deadline = Instant::now();
                        }
                    }
                }
                recv(ticks) -> _ => {}
                default(timeout) => {}
            }
            let now = Instant::now();
            let mut shared = control.lock();
            let cancelled: Vec<_> = {
                let mut w: Vec<_> = shared.cancelled.iter().copied().collect();
                w.sort_unstable();
                w
            };
            for DisplayPresenter {
                manager,
                link,
                fallback_deadline: deadline,
            } in displays.values_mut()
            {
                manager.stop_windows(&cancelled);
                if !manager.has_work() {
                    manager.retire();
                    link.set_paused(true);
                    continue;
                }
                let native = link.latest();
                let sample =
                    native.map(|(_, target)| target).or_else(|| (now >= *deadline).then_some(now));
                if let Some(sample) = sample {
                    let delay =
                        manager.tick_at(sample).unwrap_or(Duration::from_secs_f64(1.0 / 60.0));
                    // Resume fallback after three missing native refreshes.
                    *deadline = if let Some((tick, _)) = native {
                        sample
                            + Duration::try_from_secs_f64(
                                3.0 * (tick.target_timestamp - tick.timestamp),
                            )
                            .ok()
                            .filter(|d| !d.is_zero())
                            .unwrap_or(delay)
                            .min(Duration::from_millis(250))
                    } else {
                        now + delay
                    };
                }
                manager.publish_frames(&mut shared, false);
                manager.retire();
            }
            for d in displays.values() {
                d.link.set_paused(!d.manager.has_work());
            }
        }
        for d in displays.values_mut() {
            for motion in &mut d.manager.motions {
                match motion {
                    Motion::Transition(a) => a.animation.finish_all(),
                    Motion::Viewport(c) => c.stop(),
                }
                motion.complete();
            }
        }
    }

    fn retire(&mut self) {
        self.motions.retain_mut(|motion| {
            if motion.has_work() {
                return true;
            }
            motion.complete();
            false
        });
    }

    fn stop_all(&mut self) {
        for motion in &mut self.motions {
            motion.stop();
        }
        self.retire();
    }

    fn publish_frames(&self, shared: &mut PresenterControl, initialize: bool) {
        for w in self.motions.iter().flat_map(Motion::windows) {
            let (handle, frame) =
                shared.frames.entry(w.wid).or_insert_with(|| (w.handle.clone(), w.frame));
            *frame = w.frame;
            if initialize {
                *handle = w.handle.clone();
            }
        }
    }

    fn settle_and_publish(&mut self, shared: &mut PresenterControl) {
        let mut cancelled: Vec<_> = shared.cancelled.iter().copied().collect();
        cancelled.sort_unstable();
        self.stop_windows(&cancelled);
        self.handle_message(Message::Settle);
        self.publish_frames(shared, false);
        self.retire();
    }

    fn has_work(&self) -> bool { self.motions.iter().any(Motion::has_work) }

    fn stop_windows(&mut self, windows: &[WindowId]) {
        if !windows.is_empty() {
            for motion in &mut self.motions {
                motion.stop_windows(windows);
            }
        }
    }

    pub fn handle_message(&mut self, message: Message) {
        self.retire();
        match message {
            Message::Settle => {
                let now = Instant::now();
                for motion in &mut self.motions {
                    match motion {
                        Motion::Transition(a) => {
                            a.send_frame(a.started + a.animation.duration, &mut self.frames)
                        }
                        Motion::Viewport(c) => c.settle(now, &mut self.frames),
                    }
                }
                self.frames.flush();
                for motion in &mut self.motions {
                    motion.finish_frame();
                }
            }
            Message::Camera(mut camera) => {
                let old = self
                    .motions
                    .iter()
                    .position(
                        |m| matches!(m, Motion::Viewport(c) if c.identity.space == camera.identity.space),
                    )
                    .map(|idx| self.motions.swap_remove(idx));
                let begin = camera.replace(old.map(|m| {
                    let Motion::Viewport(c) = m else { unreachable!() };
                    c
                }));
                let mut windows: Vec<_> = camera.windows.iter().map(|w| w.wid).collect();
                windows.sort_unstable();
                self.stop_windows(&windows);
                if begin {
                    camera.begin();
                }
                self.motions.push(Motion::Viewport(*camera));
            }
            Message::Stop(mut windows) => {
                windows.sort_unstable();
                self.stop_windows(&windows);
            }
            Message::Replace(animation) => {
                let old = self
                    .motions
                    .iter()
                    .position(|m| matches!(m, Motion::Transition(_)))
                    .map(|idx| self.motions.swap_remove(idx));
                let next = match old {
                    Some(Motion::Transition(active)) => Some(active.replace_with(animation)),
                    None => ActiveAnimation::start(animation),
                    _ => unreachable!(),
                };
                if let Some(next) = next {
                    self.motions.push(Motion::Transition(next));
                }
            }
            Message::SkipToEnd(animation) => {
                self.motions.retain_mut(|m| {
                    if let Motion::Transition(a) = m {
                        a.animation.finish_all();
                        false
                    } else {
                        true
                    }
                });
                animation.skip_to_end();
            }
            _ => unreachable!("runner handles display control"),
        }
    }

    pub fn tick_at(&mut self, now: Instant) -> Option<Duration> {
        let delay = self
            .motions
            .iter_mut()
            .filter_map(|motion| motion.sample(now, &mut self.frames))
            .min();
        self.frames.flush();
        for motion in &mut self.motions {
            motion.finish_frame();
        }
        if !self.has_work() {
            self.frames.apps.clear();
        }
        delay
    }

    pub fn animate_layout(
        reactor: &mut Reactor,
        space: SpaceId,
        layout: &[(WindowId, CGRect)],
        is_resize: bool,
        skip_wid: Option<WindowId>,
        allow_animation: bool,
    ) -> bool {
        reactor.retire_presentations();
        let setting = reactor.layout_manager.layout_engine.layout_specific_animate_settings(space);
        let animate_camera = allow_animation
            && !reactor.reduce_motion
            && !is_resize
            && setting.unwrap_or(reactor.config.settings.animate)
            && !(setting.is_none() && power::is_low_power_mode_enabled());
        let presentation = reactor.present_camera(space, animate_camera, None, skip_wid);
        let camera = presentation.is_some();
        let presented = presentation.unwrap_or_default();
        if !animate_camera {
            let windows = layout
                .iter()
                .map(|(wid, _)| *wid)
                .filter(|wid| !presented.contains(wid))
                .collect();
            reactor.cancel_native_presentations(windows);
        }
        if !camera {
            reactor.publish_static_previews(space, skip_wid);
        }
        let Some(active_ws) =
            reactor.layout_manager.layout_engine.workspaces().active_workspace(space)
        else {
            return false;
        };
        let mut anim = Animation::new(
            reactor.config.settings.animation_fps,
            reactor.config.settings.animation_duration,
        );
        let Some(screen) = reactor.space_state.screen_by_space(space) else {
            return false;
        };
        anim.display = screen.id.as_u32();
        anim.scale = screen.backing_scale;
        let bounds = scrolling_bounds(reactor, space);
        let mut any_frame_changed = camera;

        for &(wid, target_frame) in layout {
            if presented.contains(&wid) {
                anim.mark_handled(wid);
                continue;
            }
            if skip_wid == Some(wid) {
                anim.mark_handled(wid);
                trace!(
                    ?wid,
                    "Skipping animated layout update for window currently being dragged"
                );
                continue;
            }

            let target_frame = target_frame.round();
            let Some(window) = reactor.state.windows.window(wid) else {
                continue;
            };
            let current_frame = window.frame_monotonic;
            let window_server_id = window.info.sys_id;
            let pending = window_server_id
                .and_then(|wsid| reactor.transaction_manager.get_target_frame(wsid));
            // Matching the observed frame cannot cancel an older, different target.
            if pending.is_some_and(|frame| frame.same_as(target_frame))
                || (pending.is_none() && target_frame.same_as(current_frame))
            {
                continue;
            }
            any_frame_changed = true;
            let txid = window_server_id
                .map(|wsid| reactor.transaction_manager.generate_next_txid(wsid))
                .unwrap_or_default();

            let Some(app_state) = &reactor.app_manager.apps.get(&wid.pid) else {
                debug!(?wid, "Skipping for window - app no longer exists");
                continue;
            };

            let is_active = reactor.state.windows.workspace_for_window(wid) == Some(active_ws);

            if let Some(wsid) = window_server_id {
                reactor.transaction_manager.update_txid_entries([(wsid, txid, target_frame)]);
            }
            if is_active {
                trace!(?wid, ?current_frame, ?target_frame, "Animating visible window");
                let handle = app_state.handle.with_scrolling_bounds(
                    bounds
                        .filter(|_| !reactor.layout_manager.layout_engine.is_window_floating(wid)),
                );
                anim.add_window(&handle, wid, current_frame, target_frame, txid);
            } else {
                anim.mark_handled(wid);
                trace!(
                    ?wid,
                    ?current_frame,
                    ?target_frame,
                    "Direct positioning hidden window"
                );
                if let Err(e) =
                    app_state.handle.send(Request::set_window_frame(wid, target_frame, txid, true))
                {
                    debug!(?wid, ?e, "Failed to send frame request for hidden window");
                    continue;
                }
            }

            if let Some(window) = reactor.state.windows.window_mut(wid) {
                window.frame_monotonic = target_frame;
            }
        }

        if !anim.is_empty() {
            if let Some(tx) = &reactor.animation_tx {
                let message = if !animate_camera {
                    Message::SkipToEnd(anim)
                } else {
                    Message::Replace(anim)
                };
                if let Err(err) = tx.send(message) {
                    match err.0 {
                        Message::Replace(animation) => animation.skip_to_end(),
                        Message::SkipToEnd(animation) => animation.skip_to_end(),
                        Message::Stop(..)
                        | Message::Camera(_)
                        | Message::StopCamera(_)
                        | Message::Displays(_)
                        | Message::Settle => {}
                    }
                }
            } else {
                anim.skip_to_end();
            }
        }

        any_frame_changed
    }

    pub fn instant_layout(
        reactor: &mut Reactor,
        space: SpaceId,
        layout: &[(WindowId, CGRect)],
        skip_wid: Option<WindowId>,
    ) -> bool {
        Self::instant_layout_inner(reactor, space, layout, skip_wid, false, false)
    }

    /// Apply the position-only layout used while switching virtual workspaces.
    ///
    /// Keep this entry point separate from `instant_layout`: layouts merely suppressed
    /// while a switch is in progress may still change window sizes and must use the
    /// full-frame request.
    pub fn workspace_switch_layout(
        reactor: &mut Reactor,
        space: SpaceId,
        layout: &[(WindowId, CGRect)],
        skip_wid: Option<WindowId>,
    ) -> bool {
        Self::instant_layout_inner(reactor, space, layout, skip_wid, true, false)
    }

    /// Restore native geometry after a display change invalidated cached frames.
    pub fn reapply_layout(
        reactor: &mut Reactor,
        space: SpaceId,
        layout: &[(WindowId, CGRect)],
        skip_wid: Option<WindowId>,
    ) -> bool {
        Self::instant_layout_inner(reactor, space, layout, skip_wid, false, true)
    }

    fn instant_layout_inner(
        reactor: &mut Reactor,
        space: SpaceId,
        layout: &[(WindowId, CGRect)],
        skip_wid: Option<WindowId>,
        position_only: bool,
        force_frames: bool,
    ) -> bool {
        reactor.cancel_native_presentations(layout.iter().map(|(wid, _)| *wid).collect());
        let bounds = scrolling_bounds(reactor, space);
        let active = reactor.layout_manager.layout_engine.workspaces().active_workspace(space);
        let mut per_app: HashMap<(pid_t, bool), _> = HashMap::default();
        let mut any_frame_changed = false;
        let dialogs: Vec<_> = reactor
            .dialog_parents
            .iter()
            .filter_map(|(&dialog, parent)| {
                let owner = parent.window;
                if skip_wid == Some(dialog)
                    || skip_wid == Some(owner)
                    || !reactor.is_dialog_owner(owner, space)
                    || !reactor.can_move_dialog_with_parent(dialog)
                {
                    return None;
                }
                let (_, target) = layout.iter().find(|(wid, _)| *wid == owner)?;
                let owner = reactor.state.windows.window(owner)?.frame_monotonic;
                let target = target.round();
                let target = bounds.map_or(target, |bounds| bounds.place_tile(target));
                if target.origin.x == owner.origin.x {
                    return None;
                }
                let mut frame = reactor.state.windows.window(dialog)?.frame_monotonic;
                frame.origin.x = bounds.map_or(target.origin.x + parent.offset_x, |bounds| {
                    bounds.dialog_x(target, frame.size.width, parent.offset_x)
                });
                Some((dialog, frame))
            })
            .collect();
        for &(wid, target_frame) in layout {
            if skip_wid == Some(wid) {
                trace!(?wid, "Skipping layout update for window currently being dragged");
                continue;
            }

            let constrained = bounds.is_some()
                && reactor.state.windows.workspace_for_window(wid) == active
                && !reactor.layout_manager.layout_engine.is_window_floating(wid);
            let window_store = &mut reactor.state.windows;
            let Some(window) = window_store.window_mut(wid) else {
                debug!(?wid, "Skipping layout - window no longer exists");
                continue;
            };
            let target_frame = target_frame.round();
            let target_frame = bounds
                .filter(|_| constrained)
                .map_or(target_frame, |bounds| bounds.place_tile(target_frame));
            let current_frame = window.frame_monotonic;
            if !force_frames && target_frame.same_as(current_frame) {
                continue;
            }
            if !force_frames
                && let Some(wsid) = window.info.sys_id
                && reactor
                    .transaction_manager
                    .get_target_frame(wsid)
                    .is_some_and(|pending| pending.same_as(target_frame))
            {
                trace!(?wid, ?target_frame, "Skipping redundant instant layout request");
                continue;
            }
            any_frame_changed = true;
            trace!(
                ?wid,
                ?current_frame,
                ?target_frame,
                "Instant workspace positioning"
            );

            let size_unchanged = !force_frames && current_frame.size.same_as(target_frame.size);
            window.frame_monotonic = target_frame;
            let (frames, positions, first_wsid) = per_app
                .entry((wid.pid, constrained))
                .or_insert_with(|| (Vec::new(), Vec::new(), None));
            *first_wsid = first_wsid.or(window.info.sys_id);
            if position_only && size_unchanged {
                positions.push((wid, target_frame));
            } else {
                frames.push((wid, target_frame));
            }
        }

        for ((pid, constrained), (frames, positions, first_wsid)) in per_app {
            let Some(app_state) = reactor.app_manager.apps.get(&pid) else {
                debug!(?pid, "Skipping layout update for app - app no longer exists");
                continue;
            };

            let handle = app_state.handle.with_scrolling_bounds(bounds.filter(|_| constrained));

            let txid = first_wsid
                .map(|wsid| reactor.transaction_manager.generate_next_txid(wsid))
                .unwrap_or_default();
            for wid in frames.iter().map(|(wid, _)| wid).chain(positions.iter().map(|(wid, _)| wid))
            {
                if let Some(window) = reactor.state.windows.window(*wid)
                    && let Some(wsid) = window.info.sys_id
                {
                    reactor.transaction_manager.store_txid(wsid, txid, window.frame_monotonic);
                }
            }
            let requests = [
                (!positions.is_empty()).then(|| {
                    Request::SetWindowFrames(
                        positions,
                        txid,
                        FrameMode::Position,
                        true,
                        Default::default(),
                    )
                }),
                (!frames.is_empty()).then(|| {
                    Request::SetWindowFrames(
                        frames,
                        txid,
                        FrameMode::Full,
                        true,
                        Default::default(),
                    )
                }),
            ];
            for request in requests.into_iter().flatten() {
                if let Err(e) = handle.send(request) {
                    debug!(
                        ?pid,
                        ?e,
                        "Failed to send instant layout request - app may have quit"
                    );
                    break;
                }
            }
        }

        for (dialog, frame) in dialogs {
            let Some(app) = reactor.app_manager.apps.get(&dialog.pid) else {
                continue;
            };
            let Some(window) = reactor.state.windows.window_mut(dialog) else {
                continue;
            };
            let txid = window.info.sys_id.map_or_else(TransactionId::default, |id| {
                let txid = reactor.transaction_manager.generate_next_txid(id);
                reactor.transaction_manager.store_txid(id, txid, frame);
                txid
            });
            let handle = &app.handle;
            if handle.send(Request::BeginWindowAnimation(dialog, Default::default())).is_ok() {
                handle.send_interactive_frames(std::iter::once((
                    dialog,
                    frame,
                    false,
                    txid,
                    FrameSource::DialogPosition,
                )));
                let _ = handle.send(Request::EndWindowAnimation(dialog, Default::default()));
                window.frame_monotonic.origin.x = frame.origin.x;
                any_frame_changed = true;
            }
        }
        any_frame_changed
    }
}

impl Motion {
    fn windows(&self) -> &[PresentedWindow] {
        match self {
            Self::Transition(a) => &a.animation.windows,
            Self::Viewport(c) => &c.windows,
        }
    }

    fn stop_windows(&mut self, windows: &[WindowId]) {
        match self {
            Self::Transition(a) => a.animation.windows.retain_mut(|window| {
                if windows.binary_search(&window.wid).is_ok() {
                    window.cancel(None);
                    false
                } else {
                    true
                }
            }),
            Self::Viewport(camera) => camera.cancel_windows(windows),
        }
    }

    fn stop(&mut self) {
        match self {
            Self::Transition(a) => {
                for window in &mut a.animation.windows {
                    window.cancel(None);
                }
                a.animation.windows.clear();
            }
            Self::Viewport(camera) => camera.stop(),
        }
    }

    fn has_work(&self) -> bool {
        match self {
            Self::Transition(a) => !a.animation.is_empty() && !a.is_complete(),
            Self::Viewport(c) => c.active,
        }
    }

    fn sample(&mut self, now: Instant, frames: &mut FrameBatch) -> Option<Duration> {
        match self {
            Self::Viewport(c) => {
                if now < c.geometry_started {
                    return Some(c.geometry_started - now);
                }
                let direct = c.presentation.gesturing();
                let terminal = c.geometry_progress < 1.0
                    && now.saturating_duration_since(c.geometry_started) >= c.duration;
                if c.width_transition.is_none()
                    && let Some(delay) = c.cadence.wait(now, direct || terminal || !c.animate)
                {
                    return Some(delay);
                }
                c.sample_into(now, frames);
                c.active.then_some(c.cadence.delay())
            }
            Self::Transition(a) => {
                if a.animation.is_empty() || a.is_complete() {
                    return None;
                }
                if now < a.started {
                    return Some(a.started - now);
                }
                let terminal = now.saturating_duration_since(a.started) >= a.animation.duration;
                if let Some(delay) = a.animation.cadence.wait(now, terminal) {
                    return Some(delay);
                }
                a.send_frame(now, frames);
                (!a.is_complete()).then_some(a.animation.cadence.delay())
            }
        }
    }

    fn finish_frame(&mut self) {
        match self {
            Self::Transition(a) if a.is_complete() && !a.ended => {
                a.animation.end();
                a.ended = true;
            }
            Self::Viewport(c) if !c.active => c.end(),
            _ => {}
        }
    }

    fn complete(&mut self) {
        match self {
            Self::Transition(_) => {}
            Self::Viewport(c) => {
                c.publish_state(Instant::now());
                if let Some(events) = c.events.take() {
                    events.send(super::Event::CameraFinished);
                }
            }
        }
    }
}

impl ActiveAnimation {
    fn start(mut animation: Animation) -> Option<Self> {
        if animation.is_empty() {
            return None;
        }
        animation.windows.sort_unstable_by_key(|w| w.wid.pid);
        for window in &mut animation.windows {
            window.motion = Some(FrameSpring::new(window.from, window.to, window.velocity));
        }
        animation.begin();
        let started = Instant::now();
        animation.cadence.reset(started);
        Some(Self {
            animation,
            started,
            progress: 0.0,
            ended: false,
        })
    }

    fn replace_with(self, mut next: Animation) -> Self {
        let previous_cadence = self.animation.cadence;
        for window in &mut next.windows {
            if let Some(old) = self.animation.windows.iter().find(|old| old.wid == window.wid) {
                window.from = old.frame;
                window.frame = old.frame;
                window.velocity = old.velocity;
                window.leased = old.leased;
            } else {
                window.begin();
            }
        }
        for mut old in self.animation.windows {
            if !next.handled_windows.contains(&old.wid) {
                old.from = old.frame;
                next.windows.push(old);
            } else if !next.windows.iter().any(|w| w.wid == old.wid) {
                old.cancel(None);
            }
        }
        for window in &mut next.windows {
            window.motion = Some(FrameSpring::new(window.from, window.to, window.velocity));
        }
        next.windows.sort_unstable_by_key(|w| w.wid.pid);
        let started = Instant::now();
        next.cadence.retarget(Some(previous_cadence), started);
        Self {
            animation: next,
            started,
            progress: 0.0,
            ended: false,
        }
    }

    fn send_frame(&mut self, now: Instant, frames: &mut FrameBatch) {
        let t = if self.animation.duration.is_zero() {
            1.0
        } else {
            (now.saturating_duration_since(self.started).as_secs_f64()
                / self.animation.duration.as_secs_f64())
            .clamp(0.0, 1.0)
        };
        let t = t.max(self.progress);
        let t = if self
            .animation
            .windows
            .iter()
            .filter_map(|window| window.motion)
            .all(|spring| spring.settled(t, self.animation.duration, self.animation.scale))
        {
            1.0
        } else {
            t
        };
        self.animation.stage_frame(t, frames);
        self.progress = t;
    }

    fn is_complete(&self) -> bool { self.progress >= 1.0 }
}

impl Animation {
    fn new(fps: f64, duration: f64) -> Self {
        Self {
            cadence: FrameCadence::new(fps, Instant::now()),
            duration: Duration::from_secs_f64(duration),
            display: 0,
            scale: 1.0,
            windows: vec![],
            handled_windows: vec![],
        }
    }

    fn add_window(
        &mut self,
        handle: &AppThreadHandle,
        wid: WindowId,
        start: CGRect,
        finish: CGRect,
        txid: TransactionId,
    ) {
        self.windows.push(PresentedWindow {
            parent_offset: None,
            handle: handle.clone(),
            wid,
            wsid: None,
            from: start,
            to: finish,
            fixed: false,
            announced: false,
            frame: start,
            motion: None,
            velocity: FrameVelocity::default(),
            txid,
            leased: false,
        });
        self.mark_handled(wid);
    }

    fn mark_handled(&mut self, wid: WindowId) {
        if !self.handled_windows.contains(&wid) {
            self.handled_windows.push(wid);
        }
    }

    pub fn skip_to_end(&self) {
        for window in &self.windows {
            _ = window.handle.send(Request::set_window_frame(
                window.wid,
                window.to,
                window.txid,
                true,
            ));
        }
    }

    fn is_empty(&self) -> bool { self.windows.is_empty() }

    fn begin(&mut self) {
        for window in &mut self.windows {
            window.begin();
        }
    }

    fn finish_all(&mut self) {
        let mut frames = FrameBatch::default();
        self.stage_frame(1.0, &mut frames);
        frames.flush();
        self.end();
    }

    fn stage_frame(&mut self, t: f64, frames: &mut FrameBatch) {
        stage_windows(
            &mut self.windows,
            Sample::Transition {
                progress: t,
                duration: self.duration,
            },
            frames,
            None,
        );
    }

    fn end(&mut self) {
        for window in &mut self.windows {
            window.end();
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct FrameVelocity {
    origin: CGPoint,
    size: CGSize,
}

impl FrameVelocity {
    fn add(self, other: Self) -> Self {
        Self {
            origin: CGPoint::new(self.origin.x + other.origin.x, self.origin.y + other.origin.y),
            size: CGSize::new(
                self.size.width + other.size.width,
                self.size.height + other.size.height,
            ),
        }
    }

    fn is_zero(self) -> bool { self.origin == CGPoint::ZERO && self.size == CGSize::ZERO }
}

#[derive(Clone, Copy, Debug)]
struct FrameSpring {
    from: CGRect,
    to: CGRect,
    velocity: FrameVelocity,
}

impl FrameSpring {
    fn new(from: CGRect, to: CGRect, velocity: FrameVelocity) -> Self {
        Self { from, to, velocity }
    }

    fn settled(self, progress: f64, duration: Duration, scale: f64) -> bool {
        if progress >= 1.0 || duration.is_zero() {
            return true;
        }
        let (frame, velocity) = self.sample(progress, duration);
        let displacement = subtract_frame(frame, self.to);
        let tolerance = 0.25 / scale;
        let omega = 12.0 / duration.as_secs_f64();
        let edges = |origin: CGPoint, size: CGSize| {
            [
                origin.x,
                origin.y,
                origin.x + size.width,
                origin.y + size.height,
            ]
        };
        edges(displacement.origin, displacement.size)
            .into_iter()
            .zip(edges(velocity.origin, velocity.size))
            .all(|(distance, speed)| {
                distance.abs() <= tolerance && speed.abs() / omega <= tolerance
            })
    }

    fn sample(self, progress: f64, duration: Duration) -> (CGRect, FrameVelocity) {
        if progress >= 1.0 || duration.is_zero() {
            return (self.to, FrameVelocity::default());
        }
        let omega = 12.0 / duration.as_secs_f64();
        let time = progress.max(0.0) * duration.as_secs_f64();
        let envelope = (-omega * time).exp();
        let component = |from: f64, to: f64, velocity: f64| {
            let displacement = from - to;
            let b = velocity + omega * displacement;
            (
                to + (displacement + b * time) * envelope,
                (velocity - omega * b * time) * envelope,
            )
        };
        let (x, vx) = component(self.from.origin.x, self.to.origin.x, self.velocity.origin.x);
        let (y, vy) = component(self.from.origin.y, self.to.origin.y, self.velocity.origin.y);
        let (width, vw) = component(
            self.from.size.width,
            self.to.size.width,
            self.velocity.size.width,
        );
        let (height, vh) = component(
            self.from.size.height,
            self.to.size.height,
            self.velocity.size.height,
        );
        (
            CGRect::new(CGPoint::new(x, y), CGSize::new(width, height)),
            FrameVelocity {
                origin: CGPoint::new(vx, vy),
                size: CGSize::new(vw, vh),
            },
        )
    }
}

fn add_frame(a: CGRect, b: CGRect) -> CGRect {
    CGRect::new(
        CGPoint::new(a.origin.x + b.origin.x, a.origin.y + b.origin.y),
        CGSize::new(a.size.width + b.size.width, a.size.height + b.size.height),
    )
}

fn subtract_frame(a: CGRect, b: CGRect) -> CGRect {
    CGRect::new(
        CGPoint::new(a.origin.x - b.origin.x, a.origin.y - b.origin.y),
        CGSize::new(a.size.width - b.size.width, a.size.height - b.size.height),
    )
}

fn positive_size(mut frame: CGRect, velocity: &mut FrameVelocity) -> CGRect {
    if frame.size.width < 1.0 {
        frame.size.width = 1.0;
        velocity.size.width = 0.0;
    }
    if frame.size.height < 1.0 {
        frame.size.height = 1.0;
        velocity.size.height = 0.0;
    }
    frame
}

#[cfg(test)]
mod tests {
    use objc2_core_foundation::{CGPoint, CGSize};

    use super::*;

    fn rect(origin_x: f64, origin_y: f64, width: f64, height: f64) -> CGRect {
        CGRect::new(CGPoint::new(origin_x, origin_y), CGSize::new(width, height))
    }

    fn empty_animation() -> Animation {
        let settings = crate::common::config::Config::default().settings;
        Animation::new(settings.animation_fps, settings.animation_duration)
    }

    fn animation(handle: &AppThreadHandle, wid: WindowId, from: CGRect, to: CGRect) -> Animation {
        let mut animation = empty_animation();
        animation.add_window(handle, wid, from, to, TransactionId::default());
        animation
    }

    fn transition_state(manager: &AnimationManager) -> Option<&ActiveAnimation> {
        manager.motions.iter().find_map(|m| match m {
            Motion::Transition(a) if !a.is_complete() && !a.animation.is_empty() => Some(a),
            _ => None,
        })
    }
    fn active_mut(manager: &mut AnimationManager) -> Option<&mut ActiveAnimation> {
        manager.motions.iter_mut().find_map(|m| match m {
            Motion::Transition(a) => Some(a),
            _ => None,
        })
    }
    fn camera_mut(manager: &mut AnimationManager) -> Option<&mut CameraAnimation> {
        manager.motions.iter_mut().find_map(|m| match m {
            Motion::Viewport(c) => Some(c),
            _ => None,
        })
    }

    #[test]
    fn small_resize_settles_before_deadline_with_one_exact_terminal_frame() {
        for viewport in [false, true] {
            for scale in [1., 2.] {
                let (handle, mut rx) = AppThreadHandle::channel();
                let wid = WindowId::new(1, 1);
                let from = rect(0., 0., 400., 800.);
                let to = rect(0., 0., 402., 800.);
                let mut manager = AnimationManager::new();
                let start = if viewport {
                    let mut camera = motion_camera(&handle, from, to);
                    camera.scale = scale;
                    manager.handle_message(Message::Camera(Box::new(camera)));
                    camera_mut(&mut manager).unwrap().geometry_started
                } else {
                    let mut motion = animation(&handle, wid, from, to);
                    motion.scale = scale;
                    manager.handle_message(Message::Replace(motion));
                    transition_state(&manager).unwrap().started
                };
                collect_requests(&mut rx);
                manager.tick_at(start + Duration::from_millis(100));
                let mut requests = collect_requests(&mut rx);
                if scale == 2. {
                    assert!(matches!(requests.as_slice(), [Observed::Frame { frame, .. }]
                        if frame.size.width > from.size.width && frame.size.width < to.size.width));
                    assert!(manager.has_work(), "Retina must retain visible edge motion");
                    manager.tick_at(start + Duration::from_millis(125));
                    requests = collect_requests(&mut rx);
                }
                assert_animation_frame(&requests[0], wid, to);
                assert!(matches!(requests.as_slice(), [Observed::Frame { .. },
                    Observed::Request(Request::EndWindowAnimation(id, _))] if *id == wid));
                assert!(!manager.has_work());
                manager.tick_at(start + Duration::from_millis(300));
                assert!(collect_requests(&mut rx).is_empty());
            }
        }
    }

    #[test]
    fn settling_waits_for_every_window_and_both_far_edges() {
        let (handle, mut rx) = AppThreadHandle::channel();
        for delta in [rect(2., 0., 2., 0.), rect(0., 2., 0., 2.)] {
            let from = rect(10., 10., 400., 800.);
            let to = add_frame(from, delta);
            let mut manager = AnimationManager::new();
            manager.handle_message(Message::Replace(animation(
                &handle,
                WindowId::new(1, 1),
                from,
                to,
            )));
            let start = transition_state(&manager).unwrap().started;
            collect_requests(&mut rx);
            manager.tick_at(start + Duration::from_millis(100));
            assert!(
                manager.has_work(),
                "right/bottom error is larger than either component"
            );
            assert!(
                matches!(collect_requests(&mut rx).as_slice(), [Observed::Frame { frame, .. }]
                if *frame != to)
            );
            manager.tick_at(start + Duration::from_millis(150));
            assert_animation_frame(&collect_requests(&mut rx)[0], WindowId::new(1, 1), to);
            assert!(!manager.has_work());
        }

        let small = WindowId::new(1, 1);
        let large = WindowId::new(1, 2);
        let from = rect(0., 0., 400., 800.);
        let mut motion = animation(&handle, small, from, rect(0., 0., 402., 800.));
        motion.add_window(
            &handle,
            large,
            from,
            rect(500., 0., 800., 800.),
            Default::default(),
        );
        let mut manager = AnimationManager::new();
        manager.handle_message(Message::Replace(motion));
        let start = transition_state(&manager).unwrap().started;
        collect_requests(&mut rx);
        manager.tick_at(start + Duration::from_millis(100));
        let requests = collect_requests(&mut rx);
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|r| matches!(r, Observed::Frame { .. })));
        assert!(
            manager.has_work(),
            "a small resize cannot finish a larger motion"
        );
        manager.tick_at(start + Duration::from_millis(300));
        let requests = collect_requests(&mut rx);
        assert_animation_frame(&requests[0], small, rect(0., 0., 402., 800.));
        assert_animation_frame(&requests[1], large, rect(500., 0., 800., 800.));
        assert!(!manager.has_work());
    }

    #[test]
    fn retarget_at_the_published_frame_keeps_inherited_velocity() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let wid = WindowId::new(1, 1);
        let from = rect(0., 0., 400., 800.);
        let mut manager = AnimationManager::new();
        manager.handle_message(Message::Replace(animation(
            &handle,
            wid,
            from,
            rect(500., 0., 800., 800.),
        )));
        let start = transition_state(&manager).unwrap().started;
        collect_requests(&mut rx);
        manager.tick_at(start + Duration::from_millis(50));
        let Observed::Frame { frame: published, .. } = collect_requests(&mut rx)[0] else {
            panic!("frame");
        };
        manager.handle_message(Message::Replace(animation(&handle, wid, published, published)));
        let start = transition_state(&manager).unwrap().started;
        manager.tick_at(start);
        assert!(manager.has_work(), "crossing the target at speed is not rest");
        assert!(collect_requests(&mut rx).is_empty());
        manager.tick_at(start + Duration::from_millis(1));
        assert!(
            matches!(collect_requests(&mut rx).as_slice(), [Observed::Frame { frame, .. }]
            if frame.origin.x > published.origin.x && frame.size.width > published.size.width)
        );
    }

    #[test]
    fn macos_motion_resizes_throughout_the_transition_and_finishes_exactly() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let wid = WindowId::new(1, 1);
        let from = rect(0., 0., 400., 800.);
        let to = rect(200., 100., 800., 400.);
        let mut manager = AnimationManager::new();
        manager.handle_message(Message::Replace(animation(&handle, wid, from, to)));
        let start = transition_state(&manager).unwrap().started;
        collect_requests(&mut rx);
        let mut previous = from;
        for ms in [15, 30, 75, 150, 240] {
            manager.tick_at(start + Duration::from_millis(ms));
            let requests = collect_requests(&mut rx);
            let Observed::Frame { frame, set_size, .. } = requests[0] else {
                panic!("frame");
            };
            assert!(set_size);
            assert!(frame.size.width > previous.size.width && frame.size.width < to.size.width);
            assert!(frame.size.height < previous.size.height && frame.size.height > to.size.height);
            assert!(frame.origin.x > previous.origin.x && frame.origin.x < to.origin.x);
            previous = frame;
        }
        manager.tick_at(start + Duration::from_millis(300));
        assert_animation_frame(&collect_requests(&mut rx)[0], wid, to);
        assert!(!manager.has_work());
        let mut immediate = animation(&handle, wid, from, to);
        immediate.duration = Duration::ZERO;
        manager.handle_message(Message::Replace(immediate));
        manager.tick_at(Instant::now());
        let requests = collect_requests(&mut rx);
        assert!(requests.iter().any(|request| matches!(request,
            Observed::Frame { frame, .. } if *frame == to)));
        assert!(!manager.has_work());
    }

    #[test]
    fn macos_motion_retarget_preserves_perpendicular_and_resize_velocity() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let wid = WindowId::new(1, 1);
        let from = rect(0., 0., 400., 400.);
        let mut manager = AnimationManager::new();
        manager.handle_message(Message::Replace(animation(
            &handle,
            wid,
            from,
            rect(500., 0., 800., 600.),
        )));
        let start = transition_state(&manager).unwrap().started;
        manager.tick_at(start + Duration::from_millis(50));
        collect_requests(&mut rx);
        let old = &transition_state(&manager).unwrap().animation.windows[0];
        let published = old.frame;
        let velocity = old.velocity;
        assert!(velocity.origin.x > 0. && velocity.size.width > 0.);
        manager.handle_message(Message::Replace(animation(
            &handle,
            wid,
            from,
            rect(published.origin.x, 500., 200., 700.),
        )));
        let mut frames = FrameBatch::default();
        active_mut(&mut manager).unwrap().animation.stage_frame(0., &mut frames);
        frames.flush();
        collect_requests(&mut rx);
        let next = &transition_state(&manager).unwrap().animation.windows[0];
        assert_eq!(next.frame, published);
        let epsilon = 0.0000001;
        let mut frames = FrameBatch::default();
        active_mut(&mut manager)
            .unwrap()
            .animation
            .stage_frame(epsilon / 0.3, &mut frames);
        frames.flush();
        let requests = collect_requests(&mut rx);
        let Observed::Frame { frame, .. } = requests[0] else {
            panic!("frame");
        };
        assert!(
            ((frame.origin.x - published.origin.x) / epsilon - velocity.origin.x).abs() < 0.2,
            "frame={frame:?} published={published:?} velocity={velocity:?}"
        );
        assert!(
            ((frame.size.width - published.size.width) / epsilon - velocity.size.width).abs() < 0.5
        );
        assert!(
            frame.origin.x > published.origin.x,
            "perpendicular momentum must survive"
        );
        assert!(
            frame.size.width > published.size.width,
            "width reversal must decelerate first"
        );
        let target = rect(-200., -100., 20., 50.);
        manager.handle_message(Message::Replace(animation(&handle, wid, from, target)));
        let start = transition_state(&manager).unwrap().started;
        for ms in [10, 50, 150, 300] {
            manager.tick_at(start + Duration::from_millis(ms));
            for request in collect_requests(&mut rx) {
                if let Observed::Frame { frame, .. } = request {
                    assert!(frame.size.width >= 1. && frame.size.height >= 1.);
                }
            }
        }
        assert!(!manager.has_work());
        let completed = &manager.motions[0];
        assert_eq!(completed.windows()[0].frame, target);
    }

    #[test]
    fn dragged_dialog_reverses_with_its_editor_at_neighboring_display_edges() {
        use super::super::testing::*;
        use crate::actor::reactor::{Event, Requested};
        use crate::common::config::{AppWorkspaceRule, VirtualWorkspaceSettings};
        use crate::sys::event::MouseState;

        let mut reactor = test_reactor_with_workspace_settings(&VirtualWorkspaceSettings {
            app_rules: vec![AppWorkspaceRule {
                title_regex: Some("^Live Grep$".into()),
                manage: Some(false),
                follow_parent: true,
                ..Default::default()
            }],
            ..Default::default()
        });
        let space = SpaceId::new(1);
        reactor.handle_event(space_state_event(
            [0., -1000., 1000.].map(|x| rect(x, 0., 1000., 800.)).to_vec(),
            [1, 2, 3].map(|id| Some(SpaceId::new(id))).to_vec(),
        ));
        let mut apps = Apps::new();
        apps.make_app_and_settle(&mut reactor, 1, make_windows(1));
        let editor = WindowId::new(1, 1);
        let dialog = WindowId::new(1, 2);
        let editor_x = reactor.state.windows.window(editor).unwrap().frame_monotonic.origin.x;
        let mut picker = make_window(2);
        picker.title = "Live Grep".into();
        picker.ax_role = Some("AXWindow".into());
        picker.frame = rect(editor_x + 100., 140., 280., 330.);
        reactor.handle_event(Event::WindowCreated(dialog, picker, None, None));
        let dragged = rect(editor_x + 35., 160., 280., 330.);
        reactor.handle_event(Event::WindowFrameChanged(
            dialog,
            dragged,
            None,
            Requested(false),
            Some(MouseState::Down),
        ));
        apps.requests();
        for (target_x, expected_x) in [(1400., 635.), (-1400., 35.), (150., 210.)] {
            AnimationManager::instant_layout(
                &mut reactor,
                space,
                &[(editor, rect(target_x, 20., 400., 650.))],
                None,
            );
            let mut written = Vec::new();
            for request in apps.requests() {
                if let Request::InteractiveFramesPending(queue) = request {
                    queue.drain_with(|id, frame, resize, _, source, _, _| {
                        if id == dialog {
                            assert_eq!(source, FrameSource::DialogPosition);
                            assert!(!resize);
                            written.push(frame);
                        }
                    });
                }
            }
            assert_eq!(
                written,
                [rect(expected_x, 160., 280., 330.)],
                "editor x={target_x}"
            );
            if target_x == -1400. {
                // The editor is physically stopped at x=0 on the middle display.
                reactor.handle_event(Event::WindowFrameChanged(
                    dialog,
                    rect(60., 160., 280., 330.),
                    None,
                    Requested(false),
                    Some(MouseState::Down),
                ));
            }
        }
    }

    #[test]
    fn viewport_samples_translate_only_dialog_x_after_owner_clamping() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let editor = rect(150., 20., 650., 700.);
        let dialog = rect(187., 121., 410., 360.);
        let mut camera = motion_camera(&handle, editor, editor);
        let mut child = motion_camera(&handle, dialog, dialog).windows.pop().unwrap();
        child.parent_offset = Some((camera.windows[0].wid, 37.));
        child.wid = WindowId::new(1, 2);
        camera.windows.push(child);
        let screen = rect(0., 0., 1000., 800.);
        let bound = super::super::managers::ScrollingDisplayBounds::for_screen(screen, &[
            screen,
            rect(-1000., 0., 1000., 800.),
            rect(1000., 0., 1000., 800.),
        ]);
        for (offset, expected_x) in [(2000., 0.), (-2000., 350.), (2000., 0.), (0., 150.)] {
            let mut batch = FrameBatch::default();
            stage_windows(
                &mut camera.windows,
                Sample::Viewport {
                    presentation: &camera.presentation,
                    offset,
                    scale: 1.,
                    bound,
                    progress: 1.,
                    duration: Duration::ZERO,
                    camera_velocity: 0.,
                    in_motion: false,
                },
                &mut batch,
                None,
            );
            batch.flush();
            let (_, Request::InteractiveFramesPending(queue)) = rx.try_recv().unwrap() else {
                panic!("expected position publication")
            };
            let mut child_frame = None;
            let mut editor_x = None;
            queue.drain_with(|id, frame, size, _, source, _, _| {
                if id == camera.windows[1].wid {
                    assert!(!size);
                    assert_eq!(source, FrameSource::DialogPosition);
                    child_frame = Some(frame);
                } else if id == camera.windows[0].wid {
                    editor_x = Some(frame.origin.x);
                }
            });
            assert_eq!(editor_x, Some(expected_x));
            assert_eq!(child_frame.unwrap(), rect(expected_x + 37., 121., 410., 360.));
        }
    }

    fn motion_camera(handle: &AppThreadHandle, from: CGRect, to: CGRect) -> CameraAnimation {
        use crate::layout_engine::systems::ScrollingLayoutSystem;
        let wid = WindowId::new(1, 1);
        let mut system =
            ScrollingLayoutSystem::new(&crate::common::config::ScrollingLayoutSettings {
                alignment: crate::common::config::ScrollingAlignment::Left,
                column_width_ratio: 1.0,
                max_column_width_ratio: 1.0,
                ..Default::default()
            });
        let layout = system.create_layout();
        system.add_window_after_selection(layout, wid);
        system.prepare_layout(
            layout,
            rect(0., 0., 1000., 800.),
            &Default::default(),
            &Default::default(),
        );
        let presentation = system.presentation(layout).unwrap().0;
        let now = Instant::now();
        let state = Arc::new(Mutex::new(PresentedCamera {
            viewport: presentation.snapshot(now),
            gesture: None,
            active: true,
            stopped: false,
        }));
        CameraAnimation {
            presentation,
            windows: vec![PresentedWindow {
                parent_offset: None,
                handle: handle.clone(),
                wid,
                wsid: None,
                from,
                to,
                frame: from,
                motion: None,
                velocity: FrameVelocity::default(),
                txid: TransactionId::default(),
                fixed: false,
                leased: false,
                announced: false,
            }],
            resize_backing: None,
            width_transition: None,
            geometry_started: now,
            geometry_progress: 0.,
            duration: Duration::from_millis(300),
            gesture: None,
            active: true,
            identity: CameraIdentity {
                space: SpaceId::new(1),
                workspace: VirtualWorkspaceId::default(),
                layout,
            },
            events: None,
            preview: None,
            state,
            display: 1,
            animate: true,
            scale: 1.,
            store: WindowTxStore::new(),
            cadence: FrameCadence::DisplayLinked,
            bound: None,
        }
    }

    #[test]
    fn retarget_does_not_animate_a_parked_window_across_the_viewport() {
        let (handle, _rx) = AppThreadHandle::channel();
        let screen = rect(0., 0., 1000., 800.);
        let parked = rect(999., 0., 400., 800.);
        let mut camera = motion_camera(&handle, parked, rect(-400., 0., 400., 800.));
        camera.bound = super::super::managers::ScrollingDisplayBounds::for_screen(screen, &[
            screen,
            rect(-1000., 0., 1000., 800.),
        ]);
        camera.replace(None);
        camera.begin();

        let started = camera.geometry_started;
        for elapsed in [0, 40, 80, 150, 300] {
            camera.sample(started + Duration::from_millis(elapsed));
            assert_eq!(
                camera.windows[0].frame, parked,
                "parked window became visible {elapsed}ms after retarget"
            );
        }
    }

    #[test]
    fn settled_viewport_parks_tiles_that_would_overlap_at_a_shared_edge() {
        let screen = rect(0., 0., 1000., 800.);
        for (neighbor_x, crossing_x, visible_x, parked_x) in
            [(-1000., -500., 500., 999.), (1000., 500., 0., -999.)]
        {
            let (handle, mut rx) = AppThreadHandle::channel();
            let crossing = rect(crossing_x, 0., 1000., 800.);
            let visible = rect(visible_x, 0., 500., 800.);
            let mut camera = motion_camera(&handle, screen, crossing);
            let mut neighbor = motion_camera(&handle, visible, visible).windows.pop().unwrap();
            neighbor.wid = WindowId::new(1, 2);
            camera.windows.push(neighbor);
            camera.bound = super::super::managers::ScrollingDisplayBounds::for_screen(screen, &[
                screen,
                rect(neighbor_x, 0., 1000., 800.),
            ]);

            let mut frames = FrameBatch::default();
            camera.settle(Instant::now(), &mut frames);
            frames.flush();
            let written = collect_requests(&mut rx);
            assert_eq!(written.len(), 2);
            assert_animation_pos(&written[0], WindowId::new(1, 1), CGPoint::new(parked_x, 0.));
            assert_animation_pos(&written[1], WindowId::new(1, 2), visible.origin);

            let parked = rect(parked_x, 0., 1000., 800.);
            let mut returning = motion_camera(&handle, parked, screen);
            returning.bound = camera.bound;
            returning.replace(None);
            returning.begin();
            collect_requests(&mut rx);
            returning.sample(returning.geometry_started);
            let written = collect_requests(&mut rx);
            assert_animation_pos(&written[0], WindowId::new(1, 1), screen.origin);
        }
    }

    #[test]
    fn viewport_vertical_settlement_starts_at_the_dragged_frame() {
        for direction in [-1., 1.] {
            let (handle, mut rx) = AppThreadHandle::channel();
            let rest = rect(0., 0., 500., 800.);
            let dragged = rect(0., direction * 30., 500., 800.);
            let mut camera = motion_camera(&handle, dragged, rest);
            camera.bound = super::super::managers::ScrollingDisplayBounds::for_screen(
                rect(0., 0., 1000., 800.),
                &[],
            );
            let mut manager = AnimationManager::new();
            manager.handle_message(Message::Camera(Box::new(camera)));
            let start = camera_mut(&mut manager).unwrap().geometry_started;
            collect_requests(&mut rx);
            manager.tick_at(start);
            assert!(
                matches!(collect_requests(&mut rx).as_slice(), [Observed::Frame { frame, .. }]
                if *frame == dragged)
            );
            manager.tick_at(start + Duration::from_millis(40));
            let requests = collect_requests(&mut rx);
            assert!(matches!(requests.as_slice(), [Observed::Frame { frame, .. }]
                if frame.origin.y * direction > 0. && frame.origin.y * direction < 30.));
            manager.tick_at(start + Duration::from_millis(300));
            assert!(
                matches!(&collect_requests(&mut rx)[0], Observed::Frame { frame, .. }
                if *frame == rest)
            );
            assert!(!manager.has_work());
        }
    }

    #[test]
    fn settled_viewport_resize_keeps_camera_motion_and_velocity() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let mut camera =
            motion_camera(&handle, rect(500., 0., 400., 800.), rect(0., 0., 402., 800.));
        camera.presentation.retarget(-500., 0., Instant::now(), camera.duration);
        camera.replace(None);
        camera.begin();
        let start = camera.geometry_started;
        collect_requests(&mut rx);
        camera.sample(start + Duration::from_millis(100));
        assert!(camera.active, "camera continues after geometry settles");
        assert!(camera.windows[0].motion.is_none());
        assert_eq!(camera.windows[0].frame.size.width, 402.);
        assert!(camera.windows[0].velocity.origin.x < 0.);
        assert!(camera.windows[0].velocity.size == CGSize::ZERO);
        let frame = camera.windows[0].frame;
        assert!(matches!(collect_requests(&mut rx).as_slice(), [
            Observed::Frame { .. }
        ]));
        camera.sample(start + Duration::from_millis(125));
        assert!(camera.windows[0].frame.origin.x < frame.origin.x);
        assert_eq!(camera.windows[0].frame.size.width, 402.);
        assert!(matches!(collect_requests(&mut rx).as_slice(), [
            Observed::Frame { set_size: false, .. }
        ]));
        camera.sample(start + Duration::from_millis(300));
        assert!(!camera.active);
    }

    fn fullscreen_camera(handle: &AppThreadHandle, within_gaps: bool) -> CameraAnimation {
        use crate::common::config::{GapSettings, OuterGaps, ScrollingLayoutSettings};
        use crate::layout_engine::systems::ScrollingLayoutSystem;

        let mut system = ScrollingLayoutSystem::new(&ScrollingLayoutSettings {
            column_width_ratio: 0.5,
            preserve_window_sizes: false,
            alignment: crate::common::config::ScrollingAlignment::Left,
            ..Default::default()
        });
        let layout = system.create_layout();
        let wid = WindowId::new(1, 1);
        system.add_window_after_selection(layout, wid);
        system.prepare_layout(
            layout,
            rect(0., 0., 1000., 800.),
            &Default::default(),
            &GapSettings {
                outer: OuterGaps {
                    top: 20.,
                    right: 20.,
                    bottom: 20.,
                    left: 20.,
                },
                ..Default::default()
            },
        );
        let (presentation, frames) = system.presentation(layout).unwrap();
        let tiled = presentation.target_frame(frames[0].1, false, 1.);
        if within_gaps {
            system.toggle_fullscreen_within_gaps_of_selection(layout);
        } else {
            system.toggle_fullscreen_of_selection(layout);
        }
        let (presentation, frames) = system.presentation(layout).unwrap();
        assert!(frames[0].2);
        let mut camera = motion_camera(handle, tiled, frames[0].1);
        camera.presentation = presentation;
        camera.identity.layout = layout;
        camera.windows[0].fixed = frames[0].2;
        camera
    }

    #[test]
    fn fullscreen_motion_enters_from_the_published_frame_and_finishes_exactly() {
        for within_gaps in [false, true] {
            let (handle, mut rx) = AppThreadHandle::channel();
            let mut camera = fullscreen_camera(&handle, within_gaps);
            let from = camera.windows[0].frame;
            let target = if within_gaps {
                rect(20., 20., 960., 760.)
            } else {
                rect(0., 0., 1000., 800.)
            };
            assert_eq!(camera.windows[0].to, target);
            camera.replace(None);
            camera.begin();
            collect_requests(&mut rx);
            let start = camera.geometry_started;
            camera.sample(start);
            assert!(matches!(collect_requests(&mut rx)[0],
                Observed::Frame { frame, .. } if frame == from));
            camera.sample(start + Duration::from_millis(50));
            let requests = collect_requests(&mut rx);
            let Observed::Frame { frame, set_size, .. } = requests[0] else {
                panic!("frame")
            };
            assert!(set_size);
            assert!(frame.size.width > from.size.width && frame.size.width < target.size.width);
            if !within_gaps {
                assert!(frame.origin.y < from.origin.y && frame.origin.y > target.origin.y);
                assert!(
                    frame.size.height > from.size.height && frame.size.height < target.size.height
                );
            }
            camera.sample(start + camera.duration);
            let requests = collect_requests(&mut rx);
            assert_animation_frame(&requests[0], camera.windows[0].wid, target);
            assert!(requests.iter().any(|request| matches!(
                request,
                Observed::Request(Request::EndWindowAnimation(..))
            )));
            assert!(!camera.active);
        }
    }

    #[test]
    fn fullscreen_motion_reverses_without_losing_screen_velocity() {
        for within_gaps in [false, true] {
            let (handle, mut rx) = AppThreadHandle::channel();
            let fullscreen = fullscreen_camera(&handle, within_gaps);
            let tiled = fullscreen.windows[0].frame;
            let mut previous = motion_camera(&handle, tiled, rect(100., 50., 600., 700.));
            previous.presentation.retarget(-500., 1200., Instant::now(), previous.duration);
            previous.replace(None);
            previous.begin();
            previous.sample(previous.geometry_started + Duration::from_millis(50));
            collect_requests(&mut rx);
            for fixed in [true, false, true] {
                let published = previous.windows[0].frame;
                let velocity = previous.windows[0].velocity;
                if !fixed {
                    previous.presentation.finish();
                }
                let mut next = if fixed {
                    fullscreen_camera(&handle, within_gaps)
                } else {
                    motion_camera(&handle, tiled, tiled)
                };
                next.replace(Some(previous));
                next.begin();
                let start = next.geometry_started;
                next.sample(start);
                assert_eq!(next.windows[0].frame, published);
                assert!((next.windows[0].velocity.origin.x - velocity.origin.x).abs() < 1e-6);
                assert!((next.windows[0].velocity.size.width - velocity.size.width).abs() < 1e-6);
                next.sample(start + Duration::from_nanos(100));
                let frame = next.windows[0].frame;
                assert!(
                    ((frame.origin.x - published.origin.x) * 1e7 - velocity.origin.x).abs() < 0.2
                );
                assert!(
                    ((frame.size.width - published.size.width) * 1e7 - velocity.size.width).abs()
                        < 0.5
                );
                next.sample(start + Duration::from_millis(40));
                previous = next;
            }
            previous.sample(previous.geometry_started + Duration::from_secs(2));
            assert_eq!(previous.windows[0].frame, previous.windows[0].to);
            assert!(!previous.active);
            assert!(!previous.windows[0].leased);
        }
    }

    #[test]
    fn fullscreen_motion_stays_screen_anchored_and_honors_immediate_updates() {
        for within_gaps in [false, true] {
            let (handle, mut rx) = AppThreadHandle::channel();
            let mut camera = fullscreen_camera(&handle, within_gaps);
            let target = camera.windows[0].to;
            camera.windows[0].frame = target;
            camera.presentation.retarget(-500., 1200., Instant::now(), camera.duration);
            camera.replace(None);
            camera.begin();
            for ms in [0, 30, 100, 300, 1000] {
                camera.sample(camera.geometry_started + Duration::from_millis(ms));
                assert_eq!(camera.windows[0].frame, target);
            }
            collect_requests(&mut rx);
            for disabled in [false, true] {
                let mut camera = fullscreen_camera(&handle, within_gaps);
                if disabled {
                    camera.animate = false;
                } else {
                    camera.duration = Duration::ZERO;
                }
                camera.replace(None);
                camera.begin();
                camera.sample(camera.geometry_started);
                assert_eq!(camera.windows[0].frame, target);
                assert!(!camera.active);
                assert!(!camera.windows[0].leased);
            }
        }
    }

    #[test]
    fn resisted_edge_motion_reaches_native_frames_and_release_has_no_jump() {
        use crate::common::config::{ScrollingAlignment, ScrollingLayoutSettings};
        use crate::layout_engine::systems::ScrollingLayoutSystem;
        let (handle, mut rx) = AppThreadHandle::channel();
        let wid = WindowId::new(1, 1);
        let mut system = ScrollingLayoutSystem::new(&ScrollingLayoutSettings {
            column_width_ratio: 0.5,
            preserve_window_sizes: false,
            alignment: ScrollingAlignment::Left,
            ..Default::default()
        });
        let layout = system.create_layout();
        for index in 1..=4 {
            system.add_window_after_selection(layout, WindowId::new(1, index));
        }
        system.select_window(layout, wid);
        let screen = rect(0.0, 0.0, 1000.0, 800.0);
        system.prepare_layout(layout, screen, &Default::default(), &Default::default());
        let rest = rect(0.0, 0.0, 500.0, 800.0);
        let mut camera = motion_camera(&handle, rest, rest);
        camera.bound = super::super::managers::ScrollingDisplayBounds::for_screen(screen, &[]);
        system.begin_viewport_gesture(layout, Instant::now());
        system.update_viewport_gesture(layout, 0.0, Duration::ZERO);
        system.update_viewport_gesture(layout, -200.0, Duration::from_millis(20));
        camera.presentation = system.presentation(layout).unwrap().0;
        camera.sample(Instant::now());
        let published = camera.windows[0].frame;
        assert!(published.origin.x > rest.origin.x && published.origin.x < 40.0);
        assert_eq!(published.size, rest.size);
        assert_eq!(camera.state.lock().viewport.offset, 0.0);
        collect_requests(&mut rx);
        system.end_viewport_gesture(layout, Duration::from_millis(20), true).unwrap();
        camera.presentation = system.presentation(layout).unwrap().0;
        let release_started = camera.presentation.snapshot(Instant::now()).timestamp;
        let first = camera.presentation.position_velocity(release_started).0;
        assert!((first + published.origin.x).abs() < 1.0);
        camera.sample(Instant::now() + Duration::from_secs(2));
        assert_eq!(camera.windows[0].frame, rest);
        assert!(!camera.active);
    }

    #[test]
    fn overscroll_keeps_the_outermost_tile_visible_beside_another_display() {
        use crate::common::config::{GapSettings, OuterGaps, ScrollingLayoutSettings};
        use crate::layout_engine::systems::ScrollingLayoutSystem;

        let screen = rect(0., 0., 1000., 800.);
        for (delta, gap, limit_x) in [
            (-200_f64, 0., 0.),
            (200., 0., 0.),
            (-200., 12., 24.),
            (200., 12., 0.),
        ] {
            let (handle, mut rx) = AppThreadHandle::channel();
            let wid = WindowId::new(1, 1);
            let mut system = ScrollingLayoutSystem::new(&ScrollingLayoutSettings {
                column_width_ratio: 1.,
                max_column_width_ratio: 1.,
                preserve_window_sizes: false,
                ..Default::default()
            });
            let layout = system.create_layout();
            system.add_window_after_selection(layout, wid);
            let gaps = GapSettings {
                outer: OuterGaps {
                    left: gap,
                    right: gap,
                    ..Default::default()
                },
                ..Default::default()
            };
            system.prepare_layout(layout, screen, &Default::default(), &gaps);
            let neighbor = rect(-delta.signum() * 1000., 0., 1000., 800.);
            let bounds = super::super::managers::ScrollingDisplayBounds::for_screen(screen, &[
                screen, neighbor,
            ])
            .unwrap();
            let rest = rect(gap, 0., 1000. - 2. * gap, 800.);
            let world = system.presentation(layout).unwrap().1[0].1;
            let mut camera = motion_camera(&handle, rest, world);
            camera.bound = Some(bounds);
            let scale = camera.scale;
            let prepare = |system: &ScrollingLayoutSystem| {
                let (mut presentation, frames) = system.presentation(layout).unwrap();
                presentation.prepare_gesture_bounds(
                    bounds,
                    frames.into_iter().map(|(_, frame, _)| frame),
                    scale,
                );
                presentation
            };

            assert!(system.begin_viewport_gesture(layout, Instant::now()));
            let time = Duration::from_millis(20);
            system.update_viewport_gesture(layout, delta, time);
            camera.presentation = prepare(&system);
            camera.sample(Instant::now());
            let written = collect_requests(&mut rx);
            assert_eq!(written.len(), 1);
            assert_animation_pos(&written[0], wid, CGPoint::new(limit_x, 0.));

            system.end_viewport_gesture(layout, time, true).unwrap();
            camera.presentation = prepare(&system);
            let released = camera.presentation.snapshot(Instant::now()).timestamp;
            for elapsed in [0, 20, 60, 2000] {
                camera.sample(released + Duration::from_millis(elapsed));
                let frame = camera.windows[0].frame;
                assert_eq!(frame.size, rest.size);
                assert!(
                    frame.origin.x >= 0. && frame.max().x <= 1000.,
                    "{frame:?} at {elapsed}ms"
                );
            }
            assert_eq!(camera.windows[0].frame, rest);
            assert!(!camera.active);
        }
    }

    #[test]
    fn swiping_across_shared_edges_reverses_the_live_clip_without_resizing() {
        use crate::common::config::ScrollingLayoutSettings;
        use crate::layout_engine::systems::ScrollingLayoutSystem;

        let screen = rect(0., 0., 1000., 800.);
        let windows = [
            WindowId::new(10, 1),
            WindowId::new(20, 1),
            WindowId::new(30, 1),
        ];
        for neighbor_x in [-1000., 1000.] {
            let mut system = ScrollingLayoutSystem::new(&ScrollingLayoutSettings {
                column_width_ratio: 1.,
                max_column_width_ratio: 1.,
                preserve_window_sizes: false,
                ..Default::default()
            });
            let layout = system.create_layout();
            for wid in windows {
                system.add_window_after_selection(layout, wid);
            }
            system.select_window(layout, windows[0]);
            system.prepare_layout(layout, screen, &Default::default(), &Default::default());
            assert!(system.begin_viewport_gesture(layout, Instant::now()));
            let (handle, _rx) = AppThreadHandle::channel();
            let (publisher, observer) = crate::actor::scrolling_preview::channel();
            let mut camera = motion_camera(&handle, screen, screen);
            camera.preview = Some(publisher);
            camera.bound =
                ScrollingDisplayBounds::for_screen(screen, &[rect(neighbor_x, 0., 1000., 800.)]);
            camera.windows = system
                .presentation(layout)
                .unwrap()
                .1
                .into_iter()
                .map(|(wid, frame, _)| {
                    let mut window = motion_camera(&handle, frame, frame).windows.pop().unwrap();
                    window.wid = wid;
                    window.wsid = Some(WindowServerId::new(wid.pid as u32));
                    window
                })
                .collect();
            let wid = if neighbor_x < 0. {
                windows[0]
            } else {
                windows[1]
            };
            let mut last = 0.;
            for (step, offset) in [
                0., 1., 499., 500., 501., 999., 1000., 1065., 999., 500., 499., 1., 0.,
            ]
            .into_iter()
            .enumerate()
            {
                system.update_viewport_gesture(
                    layout,
                    offset - last,
                    Duration::from_millis(step as u64 * 10),
                );
                last = offset;
                camera.presentation = system.presentation(layout).unwrap().0;
                camera.sample(Instant::now());
                let scene = observer.snapshot();
                assert!(scene.values().flatten().all(|s| {
                    s.screen == screen && s.frame.max().x >= -1000. && s.frame.min().x <= 2000.
                }));
                let slice =
                    scene.get(&camera.identity.space).into_iter().flatten().find(|s| s.wid == wid);
                let slice = slice.expect("visible or nearby tile has a capture source");
                let x = if neighbor_x < 0. {
                    -offset
                } else {
                    1000. - offset
                };
                let logical = rect(x, 0., 1000., 800.);
                let width = if neighbor_x < 0. {
                    1000. - offset
                } else {
                    offset
                };
                let expected =
                    (width > 0. && width <= 500.).then(|| rect(x.max(0.), 0., width, 800.));
                assert_eq!(slice.frame, logical);
                assert_eq!(slice.wsid, WindowServerId::new(wid.pid as u32));
                assert_eq!(slice.clip, expected);
                assert!(slice.in_motion);
                assert_eq!(
                    camera.windows.iter().find(|w| w.wid == wid).unwrap().frame.size,
                    logical.size
                );
            }
            system.end_viewport_gesture(layout, Duration::from_millis(500), false).unwrap();
            camera.presentation = system.presentation(layout).unwrap().0;
            camera.settle(Instant::now(), &mut FrameBatch::default());
            let scene = observer.snapshot();
            let settled = &scene[&camera.identity.space];
            assert!(settled.iter().any(|s| s.wid == wid));
            assert!(settled.iter().all(|s| !s.in_motion && s.clip.is_none()));
        }
    }

    #[test]
    fn static_previews_follow_the_active_workspace_without_a_presenter() {
        use super::super::testing::*;
        use crate::actor::reactor::managers::LayoutManager;

        let (mut apps, mut reactor) = test_context_with_workspace_count(2);
        let space = SpaceId::new(1);
        let neighbor = SpaceId::new(2);
        reactor.handle_event(space_state_event(
            vec![rect(0., 0., 1000., 800.), rect(-1000., 0., 1000., 800.)],
            vec![Some(space), Some(neighbor)],
        ));
        apps.make_app_and_settle(&mut reactor, 10, make_windows(5));
        let (preview, observer) = crate::actor::scrolling_preview::channel();
        reactor.preview_tx = Some(preview);
        let workspaces = reactor.layout_manager.layout_engine.workspaces_mut();
        let (workspace, layout) = workspaces.active_layout_for_space(space).unwrap();
        let LayoutSystemKind::Scrolling(system) = &mut workspaces[workspace].layout_system;
        let frames = system.presentation(layout).unwrap().1;
        let (wid, first, _) = frames[0];
        system.select_window(layout, wid);
        system.scroll_by_delta(layout, -100.);
        system.scroll_by_delta(layout, 0.75);
        LayoutManager::update_layout_instant(&mut reactor, Some(space), false).unwrap();

        let scene = observer.snapshot();
        let slice = scene[&space].iter().find(|s| s.wid == wid).unwrap();
        assert_eq!(slice.frame.size, first.size);
        let visible = slice.clip.unwrap();
        assert_eq!(visible.min().x, 0.);
        assert!(visible.size.width > 0. && visible.size.width < first.size.width / 2.);
        assert!(!slice.in_motion);
        assert!(reactor.presentations.is_empty());

        reactor.cancel_window_presentations(vec![wid]);
        assert!(observer.snapshot().values().flatten().all(|s| s.wid != wid));
        reactor.publish_static_previews(space, None);
        assert!(observer.snapshot().contains_key(&space));
        reactor.space_state.command_space = Some(space);
        reactor.handle_test_layout_command(crate::layout_engine::LayoutCommand::NextWorkspace(
            Some(false),
        ));
        assert!(observer.snapshot().is_empty());
        reactor.handle_test_layout_command(crate::layout_engine::LayoutCommand::PrevWorkspace(
            Some(false),
        ));
        assert!(observer.snapshot().contains_key(&space));
        reactor.handle_event(space_state_event(vec![rect(-1000., 0., 1000., 800.)], vec![
            Some(neighbor),
        ]));
        assert!(!observer.snapshot().contains_key(&space));
    }

    #[test]
    fn scroll_commands_and_regrabs_keep_the_native_and_preview_tiles_on_one_strip() {
        use crate::common::config::ScrollingLayoutSettings;
        use crate::layout_engine::systems::ScrollingLayoutSystem;

        let screen = rect(0., 0., 1000., 800.);
        let bounds =
            ScrollingDisplayBounds::for_screen(screen, &[rect(-1000., 0., 1000., 800.)]).unwrap();
        let mut system = ScrollingLayoutSystem::new(&ScrollingLayoutSettings {
            column_width_ratio: 0.35,
            preserve_window_sizes: false,
            ..Default::default()
        });
        let layout = system.create_layout();
        for pid in 1..=8 {
            system.add_window_after_selection(layout, WindowId::new(pid, 1));
        }
        system.select_window(layout, WindowId::new(1, 1));
        system.prepare_layout(layout, screen, &Default::default(), &Default::default());
        let (handle, _rx) = AppThreadHandle::channel();
        let (publisher, observer) = crate::actor::scrolling_preview::channel();
        let camera = |system: &ScrollingLayoutSystem| {
            let (presentation, world) = system.presentation(layout).unwrap();
            let mut camera = motion_camera(&handle, screen, screen);
            camera.bound = Some(bounds);
            camera.preview = Some(publisher.clone());
            camera.presentation = presentation;
            camera.windows = world
                .into_iter()
                .map(|(wid, frame, _)| {
                    let mut window = motion_camera(&handle, frame, frame).windows.pop().unwrap();
                    window.wid = wid;
                    window.wsid = Some(WindowServerId::new(wid.pid as u32));
                    window
                })
                .collect();
            camera
        };
        let check = |camera: &mut CameraAnimation, times: &[u64]| {
            for &elapsed in times {
                let now = camera.geometry_started + Duration::from_millis(elapsed);
                camera.sample(now);
                let (offset, _) = camera.native_viewport_motion(now);
                let scene = observer.snapshot();
                let slices = &scene[&camera.identity.space];
                for window in &camera.windows {
                    let logical = camera.presentation.logical_frame_at_offset(
                        window.to,
                        camera.scale,
                        offset,
                    );
                    if bounds.tile_preview(logical).is_some() {
                        let slice = slices.iter().find(|s| s.wid == window.wid).unwrap();
                        assert_eq!(slice.frame, logical, "backing {:?} at {elapsed}ms", window.wid);
                    }
                    let native =
                        camera.presentation.frame_at_offset(window.to, false, camera.scale, offset);
                    assert_eq!(
                        window.frame,
                        bounds.place_tile(native),
                        "native {:?} at {elapsed}ms",
                        window.wid
                    );
                }
            }
        };
        system.begin_viewport_gesture(layout, Instant::now());
        system.update_viewport_gesture(layout, 0., Duration::ZERO);
        system.update_viewport_gesture(layout, 450., Duration::from_millis(40));
        let mut tracking = camera(&system);
        tracking.sample(Instant::now());

        // Lift includes motion received after the last display tick.
        system.update_viewport_gesture(layout, 170., Duration::from_millis(50));
        system.end_viewport_gesture(layout, Duration::from_millis(50), true).unwrap();
        let mut settling = camera(&system);
        settling.replace(Some(tracking));
        settling.begin();
        check(&mut settling, &[0, 10, 25, 45]);
        system.commit_presented_viewport(layout, &settling.state.lock().viewport);

        assert!(system.begin_viewport_gesture(layout, Instant::now()));
        system.update_viewport_gesture(layout, -190., Duration::from_millis(65));
        let mut regrab = camera(&system);
        regrab.replace(Some(settling));
        check(&mut regrab, &[0, 16]);
        system.end_viewport_gesture(layout, Duration::from_millis(65), false).unwrap();
        let mut done = camera(&system);
        done.replace(Some(regrab));
        check(&mut done, &[1000]);
        assert!(!done.active);
        system.commit_presented_viewport(layout, &done.state.lock().viewport);

        // Each application's last reported frame can lag by a different amount after retirement.
        system.scroll_by_delta(layout, 1.);
        let mut command = camera(&system);
        for (window, old) in command.windows.iter_mut().zip(&done.windows) {
            window.frame = old.frame;
            window.frame.origin.x += (window.wid.pid % 3) as f64 * 29.;
            window.frame.size.width -= (window.wid.pid % 3) as f64 * 5.;
        }
        drop(done);
        command.replace(None);
        check(&mut command, &[0, 12, 28, 46]);
        system.commit_presented_viewport(layout, &command.state.lock().viewport);
        system.scroll_by_delta(layout, -0.75);
        let mut reverse = camera(&system);
        reverse.replace(Some(command));
        check(&mut reverse, &[0, 12, 28, 46, 1000]);
    }

    #[test]
    fn shared_edge_swipes_move_visible_tiles_and_settle_at_the_projected_snap() {
        use crate::common::config::{ScrollingAlignment, ScrollingLayoutSettings};
        use crate::layout_engine::systems::ScrollingLayoutSystem;

        let screen = rect(1067., -1859., 3360., 1859.);
        let bounds = super::super::managers::ScrollingDisplayBounds::for_screen(screen, &[
            screen,
            rect(-2293., -1859., 3360., 1859.),
        ])
        .unwrap();
        let first = WindowId::new(1, 1);
        let second = WindowId::new(1, 2);
        for (delta, swiping_x, snapped_offset) in [(298., 769., 0.), (1250., 4426., 1680.)] {
            let (handle, mut rx) = AppThreadHandle::channel();
            let mut system = ScrollingLayoutSystem::new(&ScrollingLayoutSettings {
                alignment: ScrollingAlignment::Left,
                column_width_ratio: 0.5,
                preserve_window_sizes: false,
                ..Default::default()
            });
            let layout = system.create_layout();
            for index in 1..=3 {
                system.add_window_after_selection(layout, WindowId::new(1, index));
            }
            system.select_window(layout, first);
            system.prepare_layout(layout, screen, &Default::default(), &Default::default());
            let (presentation, world) = system.presentation(layout).unwrap();
            let mut camera = motion_camera(&handle, screen, screen);
            camera.bound = Some(bounds);
            camera.windows = world
                .iter()
                .map(|&(wid, frame, fixed)| {
                    let rest = bounds.place_tile(presentation.target_frame(frame, fixed, 1.));
                    let mut window = motion_camera(&handle, rest, frame).windows.pop().unwrap();
                    window.wid = wid;
                    window
                })
                .collect();
            let scale = camera.scale;
            let prepare = |system: &ScrollingLayoutSystem| {
                let (mut presentation, _) = system.presentation(layout).unwrap();
                presentation.prepare_gesture_bounds(
                    bounds,
                    world.iter().map(|(_, frame, _)| *frame),
                    scale,
                );
                presentation
            };
            let time = Duration::from_millis(20);
            assert!(system.begin_viewport_gesture(layout, Instant::now()));
            system.update_viewport_gesture(layout, delta, time);
            camera.presentation = prepare(&system);
            camera.sample(Instant::now());
            let written = collect_requests(&mut rx);
            assert_animation_pos(&written[0], first, CGPoint::new(swiping_x, -1859.));
            assert_animation_pos(&written[1], second, CGPoint::new(2747. - delta, -1859.));

            let release = system.end_viewport_gesture(layout, time, true).unwrap();
            assert_eq!(release.offset, snapped_offset);
            camera.presentation = prepare(&system);
            let released = camera.presentation.snapshot(Instant::now()).timestamp;
            camera.sample(released + Duration::from_secs(2));
            if snapped_offset == 0. {
                assert_eq!(camera.windows[0].frame.origin, screen.origin);
                assert_eq!(camera.windows[1].frame.origin.x, 2747.);
            } else {
                assert_eq!(camera.windows[0].frame.origin.x, 4426.);
                assert_eq!(camera.windows[1].frame.origin.x, 1067.);
            }
        }
    }

    #[test]
    fn macos_motion_viewport_resize_has_no_eager_jump_or_stale_rewind() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let from = rect(0., 0., 400., 400.);
        let to = rect(0., 0., 800., 600.);
        let mut camera = motion_camera(&handle, from, to);
        camera.replace(None);
        let start = camera.geometry_started;
        camera.begin();
        assert!(collect_requests(&mut rx).iter().all(|request| matches!(
            request,
            Observed::Request(Request::BeginWindowAnimation(..))
        )));
        camera.sample(start);
        assert_eq!(camera.windows[0].frame, from);
        collect_requests(&mut rx);
        camera.sample(start + Duration::from_millis(30));
        let first = camera.windows[0].frame;
        assert!(first.size.width > from.size.width && first.size.width < to.size.width);
        assert!(camera.active, "stationary camera must keep a resize alive");
        camera.sample(start + Duration::from_millis(15));
        assert_eq!(
            camera.windows[0].frame, first,
            "old ticks cannot rewind a resize"
        );
        camera.sample(start + Duration::from_millis(150));
        assert!(camera.windows[0].frame.size.width > first.size.width);
        camera.sample(start + Duration::from_millis(300));
        assert_eq!(camera.windows[0].frame, to);
        assert!(!camera.active);
        camera.duration = Duration::ZERO;
        camera.active = true;
        camera.windows[0].to = from;
        camera.replace(None);
        camera.sample(camera.geometry_started);
        assert_eq!(camera.windows[0].frame, from);
        assert!(!camera.active);
    }

    #[test]
    fn macos_motion_viewport_retarget_preserves_resize_velocity() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let from = rect(0., 0., 400., 400.);
        let mut old = motion_camera(&handle, from, rect(100., 0., 800., 600.));
        old.replace(None);
        old.begin();
        old.sample(old.geometry_started + Duration::from_millis(50));
        collect_requests(&mut rx);
        let published = old.windows[0].frame;
        let velocity = old.windows[0].velocity;
        let mut next = motion_camera(&handle, from, rect(0., 100., 200., 700.));
        next.replace(Some(old));
        next.begin();
        let start = next.geometry_started;
        next.sample(start);
        assert_eq!(next.windows[0].frame, published);
        next.sample(start + Duration::from_nanos(100));
        let frame = next.windows[0].frame;
        assert!(((frame.origin.x - published.origin.x) * 1e7 - velocity.origin.x).abs() < 0.2);
        assert!(
            ((frame.size.width - published.size.width) * 1e7 - velocity.size.width).abs() < 0.5,
            "frame={frame:?} published={published:?} velocity={velocity:?}"
        );
        next.sample(start + Duration::from_secs(1));
        assert_eq!(next.windows[0].frame, rect(0., 100., 200., 700.));
        assert!(!next.active);
    }

    #[test]
    fn width_cover_places_only_the_destination_after_the_presenter_is_ready() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let (preview, _scene) = crate::actor::scrolling_preview::channel();
        let plans = preview.observe_widths();
        let full = rect(0., 0., 1000., 800.);
        let half = rect(500., 0., 500., 800.);
        let mut camera = motion_camera(&handle, half, full);
        camera.windows[0].wsid = Some(WindowServerId::new(1));
        camera.bound = ScrollingDisplayBounds::for_screen(full, &[full]);
        camera.preview = Some(preview.clone());
        camera.replace(None);
        let start = camera.geometry_started;
        let space = camera.identity.space;
        let request = plans.borrow()[&space].clone();
        assert_eq!(request.plan.tiles[0].from, half);
        assert_eq!(request.plan.tiles[0].to, full);
        camera.sample(start + Duration::from_millis(20));
        assert!(rx.try_recv().is_err());
        request.ticket.covered();
        camera.sample(start + Duration::from_millis(40));
        assert!(request.ticket.is_placed());
        assert!(
            matches!(collect_requests(&mut rx).as_slice(), [Observed::Frame {frame,..}] if *frame == full)
        );
        camera.sample(start + Duration::from_millis(60));
        assert!(rx.try_recv().is_err());

        let mut next = motion_camera(&handle, full, half);
        next.windows[0].wsid = Some(WindowServerId::new(1));
        next.bound = camera.bound;
        next.preview = Some(preview);
        next.replace(Some(camera));
        let reversed = plans.borrow()[&space].clone();
        assert!(request.ticket.is_cancelled());
        assert!(!reversed.ticket.ready_to_place());
        assert_eq!(reversed.plan.tiles[0].to, half);
        assert!(!request.ticket.covered());
        let start = next.geometry_started;
        next.sample(start + Duration::from_millis(20));
        assert!(rx.try_recv().is_err());
        reversed.ticket.covered();
        next.sample(start + Duration::from_millis(30));
        assert!(
            matches!(collect_requests(&mut rx).as_slice(), [Observed::Frame {frame,..}] if *frame == half)
        );
        reversed.ticket.finish();
        next.sample(start + Duration::from_millis(50));
        assert!(!next.active);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_cold_reversal_places_the_wide_capture_once_then_restores_the_latest_width() {
        for capture_arrives in [true, false] {
            let (handle, mut rx) = AppThreadHandle::channel();
            let (preview, _scene) = crate::actor::scrolling_preview::channel();
            let plans = preview.observe_widths();
            let full = rect(0., 0., 1000., 800.);
            let half = rect(500., 0., 500., 800.);
            let make = |target| {
                let mut camera = motion_camera(&handle, half, target);
                camera.windows[0].wsid = Some(WindowServerId::new(1));
                camera.bound = ScrollingDisplayBounds::for_screen(full, &[full]);
                camera.preview = Some(preview.clone());
                camera
            };
            let mut outward = make(full);
            outward.replace(None);
            let space = outward.identity.space;
            let wider = plans.borrow()[&space].plan.clone();
            let mut returning = make(half);
            returning.replace(Some(outward));
            let ticket = plans.borrow()[&space].ticket.clone();
            let start = returning.geometry_started;
            assert!(rx.try_recv().is_err());
            ticket.request_stage(&wider);
            returning.sample(start);
            assert!(
                matches!(collect_requests(&mut rx).as_slice(), [Observed::Frame { frame, .. }] if *frame == full)
            );
            returning.sample(start + Duration::from_millis(30));
            assert!(rx.try_recv().is_err());
            if capture_arrives {
                ticket.stage_complete();
            }
            let elapsed = if capture_arrives { 40 } else { 160 };
            returning.sample(start + Duration::from_millis(elapsed));
            assert!(
                matches!(collect_requests(&mut rx).as_slice(), [Observed::Frame { frame, .. }] if *frame == half)
            );
            assert!(ticket.is_placed());
            ticket.finish();
            returning.sample(start + Duration::from_millis(200));
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn refreshing_or_reversing_a_covered_width_before_placement_uses_only_the_latest_target() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let (preview, _scene) = crate::actor::scrolling_preview::channel();
        let plans = preview.observe_widths();
        let full = rect(0., 0., 1000., 800.);
        let half = rect(500., 0., 500., 800.);
        let make = |to| {
            let mut c = motion_camera(&handle, half, to);
            c.windows[0].wsid = Some(WindowServerId::new(1));
            c.bound = ScrollingDisplayBounds::for_screen(full, &[full]);
            c.preview = Some(preview.clone());
            c
        };
        let mut grow = make(full);
        grow.replace(None);
        let space = grow.identity.space;
        let first = plans.borrow()[&space].ticket.clone();
        first.covered();
        let mut duplicate = make(full);
        assert!(!duplicate.replace(Some(grow)));
        assert!(!first.is_finished());
        assert!(plans.borrow()[&space].ticket.ready_to_place());

        let mut shrink = make(half);
        assert!(shrink.replace(Some(duplicate)));
        assert!(first.is_cancelled());
        assert!(!first.is_placed());
        let replacement = plans.borrow()[&space].clone();
        assert_eq!(replacement.plan.tiles[0].from, full);
        assert_eq!(replacement.plan.tiles[0].to, half);
        assert!(rx.try_recv().is_err());
        replacement.ticket.covered();
        shrink.sample(shrink.geometry_started + Duration::from_millis(10));
        assert!(
            matches!(collect_requests(&mut rx).as_slice(), [Observed::Frame {frame,..}] if *frame == half)
        );
    }

    #[test]
    fn uncaptured_reversals_keep_the_original_tiles_until_the_first_cover() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let (preview, _scene) = crate::actor::scrolling_preview::channel();
        let plans = preview.observe_widths();
        let full = rect(0., 0., 1000., 800.);
        let half = rect(500., 0., 500., 800.);
        let left = rect(0., 0., 500., 800.);
        let parked = rect(-500., 0., 500., 800.);
        let make = |expanded| {
            let mut c = motion_camera(&handle, full, if expanded { full } else { half });
            let mut neighbor = motion_camera(&handle, parked, if expanded { parked } else { left })
                .windows
                .pop()
                .unwrap();
            neighbor.wid = WindowId::new(2, 1);
            neighbor.wsid = Some(WindowServerId::new(2));
            c.windows[0].wsid = Some(WindowServerId::new(1));
            c.windows.push(neighbor);
            c.bound = ScrollingDisplayBounds::for_screen(full, &[full]);
            c.preview = Some(preview.clone());
            c
        };
        let mut current = make(false);
        current.replace(None);
        let space = current.identity.space;
        let initial = plans.borrow()[&space].clone();
        assert_eq!(initial.plan.tiles.len(), 2);
        for expanded in [true, false, true, false] {
            let old = plans.borrow()[&space].ticket.clone();
            current.sample(current.geometry_started + Duration::from_millis(30));
            let mut next = make(expanded);
            next.replace(Some(current));
            let request = plans.borrow()[&space].clone();
            assert!(old.is_cancelled());
            assert!(!request.ticket.is_finished());
            assert_eq!(request.plan.tiles.len(), initial.plan.tiles.len());
            for (tile, first) in request.plan.tiles.iter().zip(&initial.plan.tiles) {
                assert_eq!((tile.wsid, tile.from), (first.wsid, first.from));
            }
            assert_eq!(request.plan.tiles[0].to, if expanded { full } else { half });
            current = next;
        }
        assert!(rx.try_recv().is_err());
        plans.borrow()[&space].ticket.covered();
        current.sample(current.geometry_started + Duration::from_millis(40));
        assert_eq!(current.windows[0].frame, half);
        assert!(plans.borrow()[&space].ticket.is_placed());
    }

    #[test]
    fn reversing_before_capture_cannot_postpone_the_native_animation_deadline() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let (preview, _scene) = crate::actor::scrolling_preview::channel();
        let plans = preview.observe_widths();
        let full = rect(0., 0., 1000., 800.);
        let half = rect(500., 0., 500., 800.);
        let make = |target| {
            let mut camera = motion_camera(&handle, half, target);
            camera.windows[0].wsid = Some(WindowServerId::new(1));
            camera.bound = ScrollingDisplayBounds::for_screen(full, &[full]);
            camera.preview = Some(preview.clone());
            camera
        };
        let mut camera = make(full);
        camera.replace(None);
        let deadline = camera.geometry_started + Duration::from_millis(160);
        for target in [half, full, half, full] {
            let mut next = make(target);
            next.replace(Some(camera));
            camera = next;
        }
        let request = plans.borrow()[&camera.identity.space].clone();
        camera.sample(deadline - Duration::from_millis(1));
        assert!(rx.try_recv().is_err());
        camera.sample(deadline);
        assert!(request.ticket.is_cancelled());
        assert_eq!(camera.windows[0].frame, half);
        collect_requests(&mut rx);
        camera.sample(deadline + Duration::from_millis(60));
        assert!(
            matches!(collect_requests(&mut rx).as_slice(), [Observed::Frame {frame,..}]
            if frame.size.width > half.size.width && frame.size.width < full.size.width)
        );
        camera.sample(deadline + camera.duration);
        assert!(
            matches!(collect_requests(&mut rx).as_slice(), [Observed::Frame {frame,..}] if *frame == full)
        );
        assert!(!camera.active);
    }

    #[test]
    fn a_timeout_at_the_original_width_keeps_the_next_key_moving() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let (preview, _scene) = crate::actor::scrolling_preview::channel();
        let plans = preview.observe_widths();
        let full = rect(0., 0., 1000., 800.);
        let half = rect(500., 0., 500., 800.);
        let make = |target| {
            let mut camera = motion_camera(&handle, half, target);
            camera.windows[0].wsid = Some(WindowServerId::new(1));
            camera.bound = ScrollingDisplayBounds::for_screen(full, &[full]);
            camera.preview = Some(preview.clone());
            camera
        };
        let mut outward = make(full);
        outward.replace(None);
        let timeout = outward.geometry_started + Duration::from_millis(160);
        let mut reversal = make(half);
        reversal.replace(Some(outward));
        reversal.sample(timeout);
        let space = reversal.identity.space;
        assert!(!reversal.active);
        assert!(plans.borrow()[&space].ticket.is_cancelled());
        collect_requests(&mut rx);

        let mut next = make(full);
        next.replace(None);
        next.sample(next.geometry_started + Duration::from_millis(40));
        assert!(matches!(collect_requests(&mut rx).as_slice(),
            [Observed::Frame {frame,..}] if half.size.width < frame.size.width && frame.size.width < full.size.width));
        assert!(!preview.continue_after_timeout(space, timeout + Duration::from_millis(161)));
    }

    #[test]
    fn a_declined_width_cover_animates_native_frames_with_the_existing_backing() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let (preview, scene) = crate::actor::scrolling_preview::channel();
        let plans = preview.observe_widths();
        let full = rect(0., 0., 1000., 800.);
        let half = rect(500., 0., 500., 800.);
        let mut camera = motion_camera(&handle, half, full);
        camera.windows[0].wsid = Some(WindowServerId::new(1));
        camera.bound = ScrollingDisplayBounds::for_screen(full, &[full]);
        camera.preview = Some(preview);
        camera.replace(None);
        let space = camera.identity.space;
        let start = camera.geometry_started;
        camera.sample(start + Duration::from_millis(40));
        assert!(rx.try_recv().is_err());

        plans.borrow()[&space].ticket.finish();
        let refused = start + Duration::from_millis(80);
        camera.sample(refused);
        assert_eq!(camera.windows[0].frame, half);
        collect_requests(&mut rx);
        camera.sample(refused + Duration::from_millis(60));
        assert!(
            matches!(collect_requests(&mut rx).as_slice(), [Observed::Frame {frame,..}]
            if frame.size.width > half.size.width && frame.size.width < full.size.width
                && (frame.max().x - full.max().x).abs() < 1.)
        );
        let mid = scene.snapshot()[&space][0];
        assert!(mid.in_motion);
        assert_eq!(mid.backing, Some(Backing { frame: full, crop: half }));
        camera.sample(refused + camera.duration);
        assert!(
            matches!(collect_requests(&mut rx).as_slice(), [Observed::Frame {frame,..}] if *frame == full)
        );
        assert!(!camera.active);
    }

    #[test]
    fn a_reversal_during_native_fallback_keeps_moving_without_a_second_capture_wait() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let (preview, _scene) = crate::actor::scrolling_preview::channel();
        let plans = preview.observe_widths();
        let full = rect(0., 0., 1000., 800.);
        let half = rect(0., 0., 500., 800.);
        let mut camera = motion_camera(&handle, full, half);
        camera.windows[0].wsid = Some(WindowServerId::new(1));
        camera.bound = ScrollingDisplayBounds::for_screen(full, &[full]);
        camera.preview = Some(preview.clone());
        camera.replace(None);
        let request = plans.borrow()[&camera.identity.space].clone();
        let fallback = camera.geometry_started + Duration::from_millis(160);
        camera.sample(fallback);
        assert!(request.ticket.is_cancelled());
        assert!(!request.ticket.covered());
        collect_requests(&mut rx);
        camera.sample(fallback + Duration::from_millis(40));
        let middle = camera.windows[0].frame;
        assert!(half.size.width < middle.size.width && middle.size.width < full.size.width);
        collect_requests(&mut rx);

        let mut reverse = motion_camera(&handle, middle, full);
        reverse.windows[0].wsid = Some(WindowServerId::new(1));
        reverse.bound = camera.bound;
        reverse.preview = Some(preview);
        reverse.replace(Some(camera));
        assert!(plans.borrow()[&reverse.identity.space].ticket.is_cancelled());
        reverse.sample(reverse.geometry_started + Duration::from_millis(80));
        let intermediate = reverse.windows[0].frame;
        assert!(
            intermediate.size.width > middle.size.width
                && intermediate.size.width < full.size.width
        );
        reverse.sample(reverse.geometry_started + reverse.duration);
        assert_eq!(reverse.windows[0].frame, full);
        assert!(!reverse.active);
    }

    #[test]
    fn right_anchored_resize_backs_the_narrow_strip_without_a_second_left_title_bar() {
        let (handle, _rx) = AppThreadHandle::channel();
        let screen = rect(0., 0., 1000., 800.);
        for (width, growing) in [(500., true), (500., false), (250., true), (250., false)] {
            let left = rect(1000. - 2. * width, 0., width, 800.);
            let right = rect(1000. - width, 0., width, 800.);
            let full = rect(left.origin.x, 0., 2. * width, 800.);
            let shifted = rect(left.origin.x - width, 0., width, 800.);
            let off_right = rect(1000., 0., width, 800.);
            let (publisher, observer) = crate::actor::scrolling_preview::channel();
            let mut camera = motion_camera(&handle, right, full);
            camera.bound = ScrollingDisplayBounds::for_screen(screen, &[screen]);
            camera.preview = Some(publisher);
            camera.windows = [(left, shifted), (right, full), (off_right, off_right)]
                .into_iter()
                .enumerate()
                .map(|(i, (small, large))| {
                    let (from, to) = if growing {
                        (small, large)
                    } else {
                        (large, small)
                    };
                    let mut window = motion_camera(&handle, from, to).windows.pop().unwrap();
                    window.wid = WindowId::new(2, i as u32 + 1);
                    window.wsid = Some(WindowServerId::new(i as u32 + 1));
                    window
                })
                .collect();
            camera.replace(None);
            for elapsed in [0, 60, 300] {
                camera.sample(camera.geometry_started + Duration::from_millis(elapsed));
                let scene = observer.snapshot();
                let slices = &scene[&camera.identity.space];
                assert_eq!(slices.len(), 3);
                assert_eq!(slices[0].backing, Some(Backing::whole(left)));
                assert_eq!(slices[1].backing, Some(Backing { frame: full, crop: right }));
                assert_eq!(slices[2].backing, None);
            }
        }
    }

    #[test]
    fn a_swipe_during_a_width_resize_keeps_the_backing_on_the_moving_strip() {
        use crate::layout_engine::systems::ScrollingLayoutSystem;

        let (handle, _rx) = AppThreadHandle::channel();
        let screen = rect(0., 0., 1000., 800.);
        let half = rect(500., 0., 500., 800.);
        let (publisher, observer) = crate::actor::scrolling_preview::channel();
        let mut camera = motion_camera(&handle, half, screen);
        let mut system = ScrollingLayoutSystem::new(&Default::default());
        let layout = system.create_layout();
        system.add_window_after_selection(layout, camera.windows[0].wid);
        system.prepare_layout(layout, screen, &Default::default(), &Default::default());
        system.begin_viewport_gesture(layout, Instant::now());
        camera.presentation = system.presentation(layout).unwrap().0;
        let mut config = crate::common::config::Config::default();
        config.settings.layout.scrolling.gestures.enabled = true;
        let settings = crate::actor::gesture::Settings::new(&config);
        let control = Control::new(&config);
        control.configure(settings, true, Vec::new());
        let context = Context::new(
            1,
            0,
            camera.identity.space,
            (true, config.settings.layout.scrolling.gestures.fingers),
            settings,
            Duration::ZERO,
        )
        .unwrap();
        camera.gesture = Some((context, control, 0., Duration::ZERO));
        camera.bound = ScrollingDisplayBounds::for_screen(screen, &[screen]);
        camera.preview = Some(publisher);
        camera.windows[0].wsid = Some(WindowServerId::new(1));
        camera.replace(None);
        camera.sample(camera.geometry_started + Duration::from_millis(40));
        let scene = observer.snapshot();
        let slice = &scene[&camera.identity.space][0];
        assert!(
            half.size.width < slice.frame.size.width && slice.frame.size.width < screen.size.width
        );
        assert_eq!(slice.backing, Some(Backing::whole(slice.frame)));
    }

    #[test]
    fn reversing_a_right_anchored_resize_between_ticks_keeps_the_right_edge() {
        let (handle, _rx) = AppThreadHandle::channel();
        let half = rect(500., 0., 500., 800.);
        let full = rect(0., 0., 1000., 800.);
        let mut old = motion_camera(&handle, half, full);
        let start = Instant::now() - Duration::from_millis(60);
        old.presentation.retarget(-500., 0., start, old.duration);
        old.replace(None);
        old.geometry_started = start;
        old.sample(start + Duration::from_millis(40));
        let published = old.windows[0].frame;
        assert!(half.size.width < published.size.width && published.size.width < full.size.width);
        assert!((published.max().x - full.max().x).abs() <= 0.5);

        let mut next = motion_camera(&handle, published, half);
        next.replace(Some(old));
        for elapsed in [0, 8, 25, 80, 300] {
            next.sample(next.geometry_started + Duration::from_millis(elapsed));
            let edge = next.windows[0].frame.max().x;
            assert!(
                (edge - full.max().x).abs() <= 0.5,
                "{elapsed}ms: right edge {edge}"
            );
        }
        assert_eq!(next.windows[0].frame, half);
    }

    #[test]
    fn macos_motion_resizing_during_camera_motion_preserves_screen_velocity() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let mut old = motion_camera(&handle, rect(0., 0., 400., 400.), rect(0., 0., 800., 600.));
        let now = Instant::now();
        old.presentation.retarget(-500., 1200., now, old.duration);
        old.replace(None);
        old.begin();
        old.sample(old.geometry_started + Duration::from_millis(50));
        collect_requests(&mut rx);
        let published = old.windows[0].frame;
        let velocity = old.windows[0].velocity;
        assert_ne!(old.presentation.position_velocity(now).1, 0.);
        let mut next = motion_camera(&handle, published, rect(0., 0., 1000., 700.));
        next.replace(Some(old));
        next.begin();
        let start = next.geometry_started;
        next.sample(start);
        assert_eq!(next.windows[0].frame, published);
        assert!((next.windows[0].velocity.origin.x - velocity.origin.x).abs() < 1e-6);
        next.sample(start + Duration::from_millis(1));
        let frame = next.windows[0].frame;
        assert!(((frame.origin.x - published.origin.x) - velocity.origin.x * 0.001).abs() < 2.);
        assert!(
            ((frame.size.width - published.size.width) - velocity.size.width * 0.001).abs() < 2.
        );
        next.sample(start + Duration::from_secs(2));
        assert_eq!(
            next.windows[0].frame,
            next.presentation.target_frame(next.windows[0].to, false, next.scale)
        );
        assert!(!next.active);
    }

    #[test]
    fn retained_frame_batch_accepts_a_fresh_producer_for_the_same_app_actor() {
        let (events, _) = crate::actor::channel();
        let (wm, _) = crate::actor::channel();
        let (spaces, sender) = crate::actor::spaces::SpacesActor::new_for_tests(events, wm);
        let guard = spaces.topology_guard();
        let (mut handle, mut requests) = AppThreadHandle::channel();
        handle.set_topology_authority(&guard, 0);
        let old = handle.clone();
        let wid = WindowId::new(1, 1);
        let frame = rect(1., 2., 300., 400.);
        let mut batch = FrameBatch::default();
        let sample =
            || std::iter::once((wid, frame, true, Default::default(), FrameSource::Viewport));
        batch.extend(&old, wid.pid, sample());
        batch.flush();
        collect_requests(&mut requests);
        sender.send(crate::actor::spaces::Event::SystemWillSleep);
        let mut running = std::pin::pin!(spaces.run());
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::future::Future::poll(running.as_mut(), &mut context).is_pending());
        handle.set_topology_authority(&guard, guard.invalidated_revision());
        assert!(old.same_actor(&handle));
        batch.extend(&handle, wid.pid, sample());
        // A late old motion must not replace or contaminate the new batch.
        batch.extend(&old, wid.pid, sample());
        batch.flush();
        let frames = collect_requests(&mut requests);
        assert!(
            matches!(frames.as_slice(), [Observed::Frame { wid: id, frame: actual, .. }]
            if *id == wid && *actual == frame)
        );
    }

    #[derive(Debug)]
    enum Observed {
        Frame {
            wid: WindowId,
            frame: CGRect,
            set_size: bool,
            txid: TransactionId,
        },
        Request(Request),
    }
    fn collect_requests(rx: &mut crate::actor::Receiver<Request>) -> Vec<Observed> {
        let mut requests = Vec::new();
        while let Ok((_, request)) = rx.try_recv() {
            if let Request::InteractiveFramesPending(queue) = request {
                queue.drain_with(|wid, frame, set_size, txid, _, _, _| {
                    requests.push(Observed::Frame { wid, frame, set_size, txid })
                });
            } else {
                requests.push(Observed::Request(request));
            }
        }
        requests
    }

    fn assert_set_window_frame(request: &Observed, wid: WindowId, frame: CGRect) {
        match request {
            Observed::Request(Request::SetWindowFrames(frames, txid, FrameMode::Full, eui, _)) => {
                let (req_wid, req_frame) = frames[0];
                assert_eq!(req_wid, wid);
                assert_eq!(req_frame, frame);
                assert_eq!(*txid, TransactionId::default());
                assert!(*eui);
            }
            _ => panic!("expected SetWindowFrame, got {request:?}"),
        }
    }

    fn assert_animation_frame(request: &Observed, wid: WindowId, frame: CGRect) {
        match request {
            Observed::Frame {
                wid: req_wid,
                frame: req_frame,
                set_size,
                txid,
            } => {
                assert_eq!(*req_wid, wid);
                assert_eq!(*req_frame, frame);
                assert!(*set_size, "expected a set_size frame");
                assert_eq!(*txid, TransactionId::default());
            }
            _ => panic!("expected coalesced frame, got {request:?}"),
        }
    }

    fn assert_animation_pos(request: &Observed, wid: WindowId, pos: CGPoint) {
        match request {
            Observed::Frame {
                wid: req_wid,
                frame,
                set_size,
                txid,
            } => {
                assert_eq!(*req_wid, wid);
                assert_eq!(frame.origin, pos);
                assert!(!*set_size, "expected a position-only frame");
                assert_eq!(*txid, TransactionId::default());
            }
            _ => panic!("expected coalesced frame, got {request:?}"),
        }
    }

    #[test]
    fn native_and_fallback_sampling_use_elapsed_time_and_finish_exactly() {
        let start = Instant::now();
        let mut results = Vec::new();
        for fps in [60.0, 120.0] {
            let (tx, mut rx) = crate::actor::channel();
            let handle = AppThreadHandle::new_for_test(tx);
            let mut a = Animation::new(fps, 0.3);
            a.add_window(
                &handle,
                WindowId::new(1, 1),
                rect(0.0, 0.0, 10.0, 10.0),
                rect(100.0, 50.0, 20.0, 30.0),
                TransactionId::default(),
            );
            let mut manager = AnimationManager::new();
            manager.handle_message(Message::Replace(a));
            active_mut(&mut manager).unwrap().started = start;
            collect_requests(&mut rx);
            let mut frames = Vec::new();
            for ms in [40, 150, 300] {
                manager.tick_at(start + Duration::from_millis(ms));
                frames.extend(collect_requests(&mut rx).into_iter().filter_map(|r| match r {
                    Observed::Frame { frame, .. } => Some(frame),
                    _ => None,
                }));
                // A duplicate wake must not advance time or replay a frame.
                manager.tick_at(start + Duration::from_millis(ms));
                assert!(collect_requests(&mut rx).is_empty());
            }
            assert_eq!(frames.len(), 3);
            assert!(frames[1].origin.x > 50.0 && frames[1].origin.x < 100.0);
            assert_eq!(frames[1].origin.y, frames[1].origin.x / 2.0);
            assert!(frames[0].size.width > 10.0 && frames[0].size.width < frames[1].size.width);
            assert!(frames[1].size.width < 20.0);
            assert_eq!(frames[2], rect(100.0, 50.0, 20.0, 30.0));
            assert!(transition_state(&manager).is_none());
            results.push(frames);
        }
        assert_eq!(results[0], results[1]);
    }

    #[test]
    fn native_ticks_respect_viewport_fps_cap() {
        for (fps, expected) in [(0., 120), (60., 60), (30., 30)] {
            let (handle, mut rx) = AppThreadHandle::channel();
            let mut camera =
                motion_camera(&handle, rect(0., 0., 500., 800.), rect(1000., 0., 500., 800.));
            camera.duration = Duration::from_secs(1);
            camera.cadence = FrameCadence::new(fps, Instant::now());
            let mut manager = AnimationManager::new();
            manager.handle_message(Message::Camera(Box::new(camera)));
            let start = camera_mut(&mut manager).unwrap().geometry_started;
            collect_requests(&mut rx);
            let mut count = 0;
            for tick in 1..=60 {
                manager.tick_at(start + Duration::from_secs_f64(tick as f64 / 120.));
                count += collect_requests(&mut rx)
                    .iter()
                    .filter(|r| matches!(r, Observed::Frame { .. }))
                    .count();
            }
            assert_eq!(count, expected / 2, "configured FPS {fps}");
            assert!(manager.has_work());
            manager.tick_at(start + Duration::from_secs(1));
            collect_requests(&mut rx);
            assert!(!manager.has_work());
            manager.tick_at(start + Duration::from_secs(2));
            assert!(collect_requests(&mut rx).is_empty());
        }
    }

    fn capped_retarget_message(
        handle: &AppThreadHandle,
        viewport: bool,
        target: f64,
        fps: f64,
    ) -> Message {
        let from = rect(0., 0., 500., 800.);
        let to = rect(target, 0., 500., 800.);
        if viewport {
            let mut camera = motion_camera(handle, from, to);
            camera.duration = Duration::from_secs(1);
            camera.cadence = FrameCadence::new(fps, Instant::now());
            Message::Camera(Box::new(camera))
        } else {
            let mut next = animation(handle, WindowId::new(1, 1), from, to);
            next.duration = Duration::from_secs(1);
            next.cadence = FrameCadence::new(fps, Instant::now());
            Message::Replace(next)
        }
    }

    fn motion_started(manager: &AnimationManager) -> Instant {
        match &manager.motions[0] {
            Motion::Transition(a) => a.started,
            Motion::Viewport(c) => c.geometry_started,
        }
    }

    fn assert_capped_retarget_publications(viewport: bool) {
        let (handle, mut rx) = AppThreadHandle::channel();
        let mut manager = AnimationManager::new();
        manager.handle_message(capped_retarget_message(&handle, viewport, 1000., 20.));
        let start = motion_started(&manager);
        let phase = start - Duration::from_millis(10);
        match &mut manager.motions[0] {
            Motion::Transition(a) => a.animation.cadence.reset(phase),
            Motion::Viewport(c) => c.cadence.reset(phase),
        }
        collect_requests(&mut rx);
        let mut previous = rect(0., 0., 500., 800.);
        for index in 0..6 {
            manager.handle_message(capped_retarget_message(
                &handle,
                viewport,
                if index % 2 == 0 { 2000. } else { -1000. },
                20.,
            ));
            assert!(collect_requests(&mut rx).is_empty());
            let deadline = phase + Duration::from_millis((index + 1) * 50);
            manager.tick_at(deadline - Duration::from_millis(5));
            assert!(
                collect_requests(&mut rx).is_empty(),
                "retarget cannot bypass the cap"
            );
            manager.tick_at(deadline);
            let requests = collect_requests(&mut rx);
            assert!(
                matches!(requests.as_slice(), [Observed::Frame { frame, .. }] if *frame != previous),
                "retarget must publish at the existing deadline: {requests:?}"
            );
            let Observed::Frame { frame, .. } = requests[0] else {
                unreachable!()
            };
            previous = frame;
            manager.tick_at(deadline);
            assert!(collect_requests(&mut rx).is_empty());
        }
    }

    #[test]
    fn ordinary_capped_retarget_publishes_during_repeated_target_changes() {
        assert_capped_retarget_publications(false);
    }

    #[test]
    fn viewport_capped_retarget_publishes_during_repeated_target_changes() {
        assert_capped_retarget_publications(true);
    }

    #[test]
    fn replacement_applies_new_fps_policy_and_keeps_due_deadlines() {
        for viewport in [false, true] {
            let (handle, mut rx) = AppThreadHandle::channel();
            let mut manager = AnimationManager::new();
            manager.handle_message(capped_retarget_message(&handle, viewport, 1000., 20.));
            collect_requests(&mut rx);
            for (fps, before, due) in [(10., 60, 100), (0., 0, 1), (20., 1, 50)] {
                manager.handle_message(capped_retarget_message(&handle, viewport, 2000., fps));
                let start = motion_started(&manager);
                if before > 0 {
                    manager.tick_at(start + Duration::from_millis(before));
                    assert!(collect_requests(&mut rx).is_empty(), "new cap must take effect");
                }
                manager.tick_at(start + Duration::from_millis(due));
                assert!(matches!(collect_requests(&mut rx).as_slice(), [
                    Observed::Frame { .. }
                ]));
            }
            let past = Instant::now() - Duration::from_millis(150);
            match &mut manager.motions[0] {
                Motion::Transition(a) => a.animation.cadence.reset(past),
                Motion::Viewport(c) => c.cadence.reset(past),
            }
            manager.handle_message(capped_retarget_message(&handle, viewport, -1000., 20.));
            let start = motion_started(&manager);
            manager.tick_at(start + Duration::from_millis(1));
            assert!(matches!(collect_requests(&mut rx).as_slice(), [
                Observed::Frame { .. }
            ]));
            manager.tick_at(start + Duration::from_millis(5));
            assert!(
                collect_requests(&mut rx).is_empty(),
                "missed ticks cannot replay"
            );
        }
    }

    #[test]
    fn settling_motion_publishes_exact_targets_and_releases_leases_once() {
        for viewport in [false, true] {
            let (handle, mut rx) = AppThreadHandle::channel();
            let wid = WindowId::new(1, 1);
            let from = rect(0., 0., 400., 800.);
            let to = rect(500., 0., 800., 800.);
            let mut manager = AnimationManager::new();
            if viewport {
                manager.handle_message(Message::Camera(Box::new(motion_camera(&handle, from, to))));
            } else {
                manager.handle_message(Message::Replace(animation(&handle, wid, from, to)));
            }
            manager.tick_at(Instant::now() + Duration::from_millis(40));
            collect_requests(&mut rx);
            let mut control = PresenterControl::default();
            manager.publish_frames(&mut control, true);
            manager.settle_and_publish(&mut control);
            let requests = collect_requests(&mut rx);
            assert_animation_frame(&requests[0], wid, to);
            assert_eq!(
                requests
                    .iter()
                    .filter(|r| matches!(r,
                        Observed::Request(Request::EndWindowAnimation(id, _)) if *id == wid
                    ))
                    .count(),
                1
            );
            assert_eq!(control.frame(wid, from), to);
            assert!(!manager.has_work());
            manager.handle_message(Message::Settle);
            assert!(collect_requests(&mut rx).is_empty());
        }
    }

    #[test]
    fn native_ticks_gate_generic_fps_skip_missed_intervals_and_keep_displays_independent() {
        let start = Instant::now();
        for (fps, expected) in [(0.0, 120), (60.0, 60), (30.0, 30)] {
            let (handle, mut rx) = AppThreadHandle::channel();
            let mut a = Animation::new(fps, 1.0);
            let wid = WindowId::new(1, 1);
            a.add_window(
                &handle,
                wid,
                rect(0.0, 0.0, 10.0, 10.0),
                rect(1000.0, 0.0, 10.0, 10.0),
                TransactionId::default(),
            );
            let mut manager = AnimationManager::new();
            manager.handle_message(Message::Replace(a));
            let active = active_mut(&mut manager).unwrap();
            active.started = start;
            active.animation.cadence.reset(start);
            collect_requests(&mut rx);
            let mut count = 0;
            for tick in 1..=60 {
                manager.tick_at(start + Duration::from_secs_f64(tick as f64 / 120.0));
                count += collect_requests(&mut rx)
                    .iter()
                    .filter(|r| matches!(r, Observed::Frame { .. }))
                    .count();
            }
            assert_eq!(count, expected / 2);
            assert!(manager.has_work());
            manager.tick_at(start + Duration::from_secs(1));
            collect_requests(&mut rx);
            assert!(!manager.has_work());
            manager.tick_at(start + Duration::from_secs(2));
            assert!(collect_requests(&mut rx).is_empty());
        }
        let (handle, mut rx) = AppThreadHandle::channel();
        let wid = WindowId::new(1, 1);
        let mut a = animation(
            &handle,
            wid,
            rect(0.0, 0.0, 10.0, 10.0),
            rect(1000.0, 0.0, 10.0, 10.0),
        );
        a.cadence = FrameCadence::new(50., start);
        a.duration = Duration::from_secs(1);
        let mut manager = AnimationManager::new();
        manager.handle_message(Message::Replace(a));
        let active = active_mut(&mut manager).unwrap();
        active.started = start;
        active.animation.cadence.reset(start);
        collect_requests(&mut rx);
        manager.tick_at(start + Duration::from_millis(200));
        let frames = collect_requests(&mut rx);
        assert_eq!(frames.len(), 1, "missed frames must not replay");
        let Observed::Frame { frame: last, .. } = frames[0] else {
            panic!("frame");
        };
        manager.handle_message(Message::Replace(animation(
            &handle,
            wid,
            last,
            rect(2000.0, 0.0, 10.0, 10.0),
        )));
        assert_eq!(
            transition_state(&manager).unwrap().animation.windows[0].from,
            last
        );
        manager.tick_at(transition_state(&manager).unwrap().started - Duration::from_millis(1));
        assert!(
            collect_requests(&mut rx).is_empty(),
            "old timestamps cannot sample a new transition"
        );
    }

    #[test]
    fn completed_camera_keeps_its_offset_after_native_window_clamping() {
        use crate::common::config::{ScrollingAlignment, ScrollingLayoutSettings};
        use crate::layout_engine::systems::ScrollingLayoutSystem;
        use crate::layout_engine::{Direction, ResizeOrientation};

        let (handle, _rx) = AppThreadHandle::channel();
        let hidden = WindowId::new(1, 1);
        let visible = WindowId::new(1, 2);
        let mut system = ScrollingLayoutSystem::new(&ScrollingLayoutSettings {
            column_width_ratio: 1.0,
            max_column_width_ratio: 1.0,
            alignment: ScrollingAlignment::Left,
            preserve_window_sizes: false,
            ..Default::default()
        });
        let layout = system.create_layout();
        system.add_window_after_selection(layout, hidden);
        system.add_window_after_selection(layout, visible);
        system.select_window(layout, hidden);
        system.prepare_layout(
            layout,
            rect(0.0, 0.0, 1000.0, 800.0),
            &Default::default(),
            &Default::default(),
        );
        let make_camera = |system: &ScrollingLayoutSystem,
                           native: &[(WindowId, CGRect)],
                           control: &PresenterControl| {
            let (presentation, frames) = system.presentation(layout).unwrap();
            let state = Arc::new(Mutex::new(PresentedCamera {
                viewport: presentation.snapshot(Instant::now()),
                gesture: None,
                active: true,
                stopped: false,
            }));
            CameraAnimation {
                presentation,
                resize_backing: None,
                width_transition: None,
                geometry_started: Instant::now(),
                geometry_progress: 0.0,
                duration: Duration::from_secs_f64(0.3),
                windows: frames
                    .into_iter()
                    .map(|(wid, world, fixed)| {
                        let frame =
                            control.frame(wid, native.iter().find(|(id, _)| *id == wid).unwrap().1);
                        PresentedWindow {
                            parent_offset: None,
                            handle: handle.clone(),
                            wid,
                            wsid: None,
                            from: frame,
                            to: world,
                            fixed,
                            announced: false,
                            leased: false,
                            frame,
                            motion: None,
                            velocity: FrameVelocity::default(),
                            txid: TransactionId::default(),
                        }
                    })
                    .collect(),
                gesture: None,
                active: true,
                identity: CameraIdentity {
                    space: SpaceId::new(1),
                    workspace: VirtualWorkspaceId::default(),
                    layout,
                },
                events: None,
                preview: None,
                state,
                display: 1,
                animate: true,
                scale: 1.0,
                store: WindowTxStore::new(),
                cadence: FrameCadence::DisplayLinked,
                bound: None,
            }
        };
        let mut control = PresenterControl::default();
        let native = vec![
            (hidden, rect(0.0, 0.0, 1000.0, 800.0)),
            (visible, rect(1000.0, 0.0, 1000.0, 800.0)),
        ];
        system.select_window(layout, visible);
        let mut manager = AnimationManager::new();
        let camera = make_camera(&system, &native, &control);
        let state = camera.state.clone();
        manager.handle_message(Message::Camera(Box::new(camera)));
        assert_eq!(camera_mut(&mut manager).unwrap().presentation.offset(), 0.0);
        let started = Instant::now();
        manager.tick_at(started + Duration::from_millis(50));
        let offset = camera_mut(&mut manager).unwrap().presentation.offset();
        assert!(
            offset > 0.0 && offset < 1000.0,
            "focus changes must still animate"
        );
        manager.tick_at(started + Duration::from_secs(2));
        system.commit_presented_viewport(layout, &state.lock().viewport);
        manager.publish_frames(&mut control, false);
        manager.retire();
        assert!(manager.motions.is_empty());

        // The completed animation parked the first window at -1000. macOS
        // reports it 40 points farther right. A click in the selected window
        // must not turn that native correction into a new viewport position.
        let native = vec![
            (hidden, rect(-960.0, 0.0, 1000.0, 800.0)),
            (visible, rect(0.0, 0.0, 1000.0, 800.0)),
        ];
        system.select_window(layout, visible);
        manager.handle_message(Message::Camera(Box::new(make_camera(
            &system, &native, &control,
        ))));
        assert_eq!(
            camera_mut(&mut manager).unwrap().presentation.offset(),
            1000.0,
            "an unchanged viewport must keep its completed offset"
        );
        manager.tick_at(Instant::now() + Duration::from_millis(16));
        let camera = camera_mut(&mut manager).unwrap();
        assert_eq!(
            camera.windows.iter().find(|w| w.wid == visible).unwrap().frame,
            rect(0.0, 0.0, 1000.0, 800.0)
        );
        assert_eq!(camera.presentation.offset(), 1000.0);
        assert!(!manager.has_work(), "a click must not start another scroll");

        // Reorders commit immediately, but both windows start at their last
        // publication, including when another reorder interrupts the swap.
        let Motion::Viewport(mut old) = manager.motions.pop().unwrap() else {
            panic!("viewport");
        };
        for direction in [Direction::Left, Direction::Right] {
            let before: Vec<_> = old.windows.iter().map(|w| (w.wid, w.frame)).collect();
            assert!(system.move_selection(layout, direction));
            let (_, targets) = system.presentation(layout).unwrap();
            let moved = targets.iter().find(|(wid, _, _)| *wid == visible).unwrap().1;
            let neighbor = targets.iter().find(|(wid, _, _)| *wid == hidden).unwrap().1;
            assert_eq!(moved.origin.x < neighbor.origin.x, direction == Direction::Left);
            let started = Instant::now();
            let mut next = make_camera(&system, &before, &control);
            next.replace(Some(old));
            next.begin();
            next.sample(started);
            for window in &next.windows {
                assert_eq!(
                    window.frame.origin,
                    before.iter().find(|(id, _)| *id == window.wid).unwrap().1.origin
                );
                assert_eq!(window.frame.size, window.to.size);
            }
            next.sample(started + Duration::from_millis(40));
            assert!(next.active);
            let neighbor = next.windows.iter().find(|window| window.wid == hidden).unwrap();
            assert_ne!(
                neighbor.frame.origin,
                before.iter().find(|(id, _)| *id == hidden).unwrap().1.origin
            );
            old = next;
        }
        old.sample(Instant::now() + Duration::from_secs(2));
        assert!(!old.active);
        for window in &old.windows {
            assert_eq!(
                window.frame,
                old.presentation.target_frame(window.to, window.fixed, old.scale)
            );
            assert!(!window.leased);
        }
        system.commit_presented_viewport(layout, &old.state.lock().viewport);
        manager.motions.push(Motion::Viewport(old));
        manager.publish_frames(&mut control, false);
        manager.retire();
        assert!(manager.motions.is_empty());
        let before: Vec<_> =
            control.frames.iter().map(|(wid, (_, frame))| (*wid, *frame)).collect();
        assert!(system.move_selection(layout, Direction::Left));
        let started = Instant::now();
        let mut next = make_camera(&system, &before, &control);
        next.replace(None);
        next.sample(started);
        for window in &next.windows {
            assert_eq!(
                window.frame.origin,
                before.iter().find(|(id, _)| *id == window.wid).unwrap().1.origin
            );
        }

        // Unequal widths: move the first of three columns past its neighbor.
        next.sample(Instant::now() + Duration::from_secs(2));
        system.commit_presented_viewport(layout, &next.state.lock().viewport);
        system.resize_selection_by(
            layout,
            -0.4,
            ResizeOrientation::Horizontal,
            crate::layout_engine::HorizontalResizeAnchor::Left,
        );
        system.add_window_after_selection(layout, WindowId::new(1, 3));
        system.select_window(layout, visible);
        let before: Vec<_> =
            crate::layout_engine::systems::scrolling::tests::presented_frames(&system, layout)
                .collect();
        let mut old = make_camera(&system, &before, &PresenterControl::default());
        old.replace(None);
        old.sample(Instant::now() + Duration::from_secs(2));
        system.commit_presented_viewport(layout, &old.state.lock().viewport);
        let before: Vec<_> = old.windows.iter().map(|w| (w.wid, w.frame)).collect();
        assert!(system.move_selection(layout, Direction::Right));
        assert_eq!(system.window_slot(layout, visible), Some(vec![1, 0]));
        let started = Instant::now();
        let mut next = make_camera(&system, &before, &PresenterControl::default());
        next.replace(Some(old));
        next.sample(started);
        for window in &next.windows {
            assert_eq!(
                window.frame,
                before.iter().find(|(id, _)| *id == window.wid).unwrap().1
            );
        }
        next.sample(started + Duration::from_millis(40));
        let neighbor = next.windows.iter().find(|w| w.wid == WindowId::new(1, 3)).unwrap();
        assert!(
            neighbor.frame.origin.x
                < before.iter().find(|(id, _)| *id == neighbor.wid).unwrap().1.origin.x
        );

        // Removing a preceding column rebases an in-flight camera. Preserve
        // both its position in the new coordinates and its ongoing velocity.
        system.commit_presented_viewport(layout, &next.state.lock().viewport);
        system.remove_window(WindowId::new(1, 3));
        system.scroll_by_delta(layout, 0.1);
        let mut replacement = make_camera(&system, &before, &PresenterControl::default());
        assert!(!replacement.presentation.animated());
        let delta = replacement.presentation.offset() - next.presentation.offset();
        assert_eq!(delta, -1000.0);
        let (position, velocity) = next.presentation.position_velocity(started);
        assert_ne!(velocity, 0.0);
        replacement.replace(Some(next));
        let handoff = replacement.presentation.snapshot(started);
        assert!((handoff.offset - position - delta).abs() < 1e-9);
        assert!((handoff.velocity - velocity).abs() < 1e-9);
    }

    #[test]
    fn generic_camera_drag_handoffs_fence_old_frames_and_retire_work() {
        use crate::layout_engine::systems::ScrollingLayoutSystem;
        let (handle, mut rx) = AppThreadHandle::channel();
        let wid = WindowId::new(1, 1);
        let mut manager = AnimationManager::new();
        manager.handle_message(Message::Replace(animation(
            &handle,
            wid,
            rect(0.0, 0.0, 10.0, 10.0),
            rect(100.0, 0.0, 10.0, 10.0),
        )));
        collect_requests(&mut rx);
        let now = transition_state(&manager).unwrap().started + Duration::from_millis(100);
        manager.tick_at(now);
        let Request::InteractiveFramesPending(old_wake) = rx.try_recv().unwrap().1 else {
            panic!("wake");
        };
        let mut system = ScrollingLayoutSystem::new(&Default::default());
        let layout = system.create_layout();
        system.add_window_after_selection(layout, wid);
        system.prepare_layout(
            layout,
            rect(0.0, 0.0, 1000.0, 800.0),
            &Default::default(),
            &Default::default(),
        );
        system.begin_viewport_gesture(layout, now);
        let store = WindowTxStore::new();
        let wsid = WindowServerId::new(1);
        let camera = CameraAnimation {
            presentation: system.presentation(layout).unwrap().0,
            resize_backing: None,
            width_transition: None,
            geometry_started: Instant::now(),
            geometry_progress: 0.0,
            duration: Duration::from_secs_f64(0.3),
            windows: vec![PresentedWindow {
                parent_offset: None,
                handle: handle.clone(),
                wid,
                wsid: Some(wsid),
                from: rect(0.0, 0.0, 10.0, 10.0),
                to: system.presentation(layout).unwrap().1[0].1,
                fixed: false,
                announced: false,
                leased: false,
                frame: rect(0.0, 0.0, 10.0, 10.0),
                motion: None,
                velocity: FrameVelocity::default(),
                txid: TransactionId::default(),
            }],
            gesture: None,
            active: true,
            identity: CameraIdentity {
                space: SpaceId::new(1),
                workspace: VirtualWorkspaceId::default(),
                layout,
            },
            events: None,
            preview: None,
            state: Arc::new(Mutex::new(PresentedCamera {
                viewport: system.presentation(layout).unwrap().0.snapshot(now),
                gesture: None,
                active: true,
                stopped: false,
            })),
            display: 1,
            animate: false,
            scale: 2.0,
            store: store.clone(),
            cadence: FrameCadence::DisplayLinked,
            bound: None,
        };
        manager.handle_message(Message::Camera(Box::new(camera)));
        assert!(transition_state(&manager).is_none());
        let Request::CancelWindowAnimation(_, through, _) = rx.try_recv().unwrap().1 else {
            panic!("cancel");
        };
        assert!(
            matches!(rx.try_recv().unwrap().1, Request::BeginWindowAnimation(id, _) if id == wid)
        );
        // A native camera frame reuses the old outstanding generic wake.
        camera_mut(&mut manager).unwrap().windows[0].to.origin.x += 0.5;
        camera_mut(&mut manager).unwrap().sample(now);
        assert!(rx.try_recv().is_err());
        old_wake.drain_with(|id, frame, _, _, source, sequence, _| {
            assert_eq!(id, wid);
            assert_eq!(source, FrameSource::Viewport);
            assert!(sequence > through);
            assert_eq!(
                frame.origin.x.fract().abs(),
                0.5,
                "camera must use its cached 2x scale"
            );
        });
        let presentation_txid = store.last_txid(&wsid);
        // Camera work remains eligible on consecutive 120Hz input refreshes.
        for tick in 1..=2 {
            let camera = camera_mut(&mut manager).unwrap();
            camera.presentation.update(0.001, Duration::from_millis(tick * 8));
            camera.sample(now + Duration::from_secs_f64(tick as f64 / 120.0));
            assert_eq!(collect_requests(&mut rx).len(), 1);
            assert_eq!(
                store.last_txid(&wsid),
                presentation_txid,
                "display sampling cannot advance transactions"
            );
            assert_eq!(
                store.get(&wsid).unwrap().target,
                None,
                "free gestures have no semantic target"
            );
        }
        camera_mut(&mut manager)
            .unwrap()
            .presentation
            .update(0.001, Duration::from_millis(30));
        camera_mut(&mut manager).unwrap().sample(now + Duration::from_millis(30));
        let Request::InteractiveFramesPending(old_wake) = rx.try_recv().unwrap().1 else {
            panic!("wake");
        };
        manager.handle_message(Message::Stop(vec![wid]));
        let Request::CancelWindowAnimation(_, through, _) = rx.try_recv().unwrap().1 else {
            panic!("cancel");
        };
        let dragged = rect(12.0, 34.0, 10.0, 10.0);
        handle.send_interactive_frame(
            wid,
            dragged,
            false,
            TransactionId::default(),
            FrameSource::Drag,
        );
        camera_mut(&mut manager).unwrap().sample(now + Duration::from_secs(1));
        assert!(!manager.has_work());
        assert!(rx.try_recv().is_err());
        old_wake.drain_with(|_, frame, _, _, source, sequence, _| {
            assert_eq!(frame, dragged);
            assert_eq!(source, FrameSource::Drag);
            assert!(sequence > through);
        });
        system.cancel_viewport_gesture(layout);
        {
            let c = camera_mut(&mut manager).unwrap();
            let (presentation, frames) = system.presentation(layout).unwrap();
            c.presentation = presentation;
            let mut base_frame = frames[0].1;
            base_frame.origin.x += 0.5;
            c.windows.push(PresentedWindow {
                parent_offset: None,
                handle,
                wid,
                wsid: None,
                from: dragged,
                to: base_frame,
                fixed: false,
                announced: false,
                leased: false,
                frame: dragged,
                motion: None,
                velocity: FrameVelocity::default(),
                txid: TransactionId::default(),
            });
            c.active = true;
            c.begin();
            collect_requests(&mut rx);
            c.sample(now);
            assert!(!c.active, "instant target must retire immediately");
        }
        let requests = collect_requests(&mut rx);
        let Observed::Frame { frame, .. } = requests[0] else {
            panic!("frame");
        };
        assert_eq!(frame.origin.x.fract().abs(), 0.5);
        assert!(
            matches!(requests[1], Observed::Request(Request::EndWindowAnimation(id, _)) if id == wid)
        );

        // A completed camera must wake semantic reconciliation and leave the
        // presenter even when no new reactor command arrives.
        let idx = manager.motions.iter().position(|m| matches!(m, Motion::Viewport(_))).unwrap();
        let Motion::Viewport(mut camera) = manager.motions.swap_remove(idx) else {
            panic!("viewport");
        };
        // Removing completed cameras must not make the next focus jump instant.
        system.scroll_by_delta(layout, 1.0);
        camera.presentation = system.presentation(layout).unwrap().0;
        camera.animate = true;
        camera.active = true;
        let before = camera.windows[0].frame;
        let restarted = Instant::now();
        camera.replace(None);
        assert_eq!(
            camera.presentation.frame_at_offset(
                camera.windows[0].to,
                false,
                2.0,
                camera.presentation.offset()
            ),
            before
        );
        let target = camera.presentation.target();
        let from = camera.presentation.offset();
        assert_ne!(from, target, "next camera must start at the displayed position");
        camera.sample(restarted + Duration::from_millis(50));
        let current = camera.presentation.offset();
        assert!(
            (current - from) * (target - from) > 0.0 && (target - current) * (target - from) > 0.0
        );
        camera.sample(restarted + Duration::from_secs(1));
        assert!(!camera.active);
        assert_eq!(camera.presentation.offset(), target);
        collect_requests(&mut rx);
        camera.animate = false;
        camera.active = true;
        let expected_final = camera.windows[0].frame;
        let (sender, commands_rx) = AnimationSender::channel();
        let (events, mut events_rx) = crate::actor::channel();
        camera.events = Some(events);
        let state = camera.state.clone();
        state.lock().active = true;
        let runner = std::thread::spawn(move || AnimationManager::run(commands_rx));
        sender.send(Message::Camera(Box::new(camera))).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while state.lock().active && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(
            !state.lock().active,
            "completion cannot depend on another reactor event"
        );
        assert_eq!(sender.control.lock().frames[&wid].1, expected_final);
        drop(sender);
        runner.join().unwrap();
        assert!(matches!(
            events_rx.try_recv().unwrap().1,
            super::super::Event::CameraFinished
        ));
        let terminal = collect_requests(&mut rx);
        assert!(matches!(terminal.as_slice(), [
            Observed::Request(Request::BeginWindowAnimation(_, _)),
            Observed::Frame { frame, .. },
            Observed::Request(Request::EndWindowAnimation(_, _))
        ] if *frame == expected_final));
    }

    #[test]
    fn display_transfer_resets_scrolling_frames_and_preserves_tiling() {
        use wm_protocol::DisplaySelector;

        use super::super::testing::*;
        use super::super::{Command, Event, ReactorCommand};

        let (mut apps, mut reactor) = test_context();
        let spaces = [SpaceId::new(1), SpaceId::new(2)];
        let screens = [rect(0., 0., 1000., 800.), rect(0., -1000., 1000., 800.)];
        reactor.handle_event(space_state_event(screens.to_vec(), spaces.map(Some).to_vec()));
        apps.make_app_and_settle(&mut reactor, 1, make_windows(2));
        let wid = WindowId::new(1, 1);
        let (sender, mut receiver) = AnimationSender::channel();
        reactor.animation_tx = Some(sender);
        let handle = reactor.app_manager.apps[&1].handle.clone();
        for turn in 0..4 {
            let source = turn % 2;
            let target = 1 - source;
            reactor.space_state.command_space = Some(spaces[source]);
            let retained = rect(20., screens[source].origin.y + 30., 400., 500.);
            reactor
                .animation_tx
                .as_ref()
                .unwrap()
                .control
                .lock()
                .frames
                .insert(wid, (handle.clone(), retained));
            // Within a Space, a new camera must preserve the last publication.
            reactor.present_camera(spaces[source], true, None, None).unwrap();
            let Message::Camera(source_camera) = receiver.commands.try_recv().unwrap() else {
                panic!("expected source camera");
            };
            assert_eq!(
                source_camera.windows.iter().find(|w| w.wid == wid).unwrap().frame,
                retained
            );
            // Leave older work queued across the cancellation fence.
            reactor
                .animation_tx
                .as_ref()
                .unwrap()
                .send(Message::Camera(source_camera))
                .unwrap();
            let uuid = reactor
                .space_state
                .screen_by_space(spaces[target])
                .unwrap()
                .display_uuid
                .clone();
            reactor.handle_event(Event::Command(Command::Reactor(
                ReactorCommand::MoveWindowToDisplay {
                    selector: if turn % 2 == 0 {
                        DisplaySelector::Uuid(uuid)
                    } else {
                        DisplaySelector::Direction(wm_protocol::Direction::Down)
                    },
                    window_id: Some(1),
                },
            )));
            let queued: Vec<_> = receiver.commands.try_iter().collect();
            let stop = queued
                .iter()
                .position(|m| matches!(m, Message::Stop(ids) if ids == &[wid]))
                .expect("transfer must fence the source presentation");
            let destination = queued
                .iter()
                .position(|m| matches!(m, Message::Camera(c) if c.identity.space == spaces[target]))
                .expect("destination camera");
            assert!(stop < destination);
            let Message::Camera(camera) = &queued[destination] else {
                unreachable!()
            };
            let window = camera.windows.iter().find(|w| w.wid == wid).unwrap();
            assert_eq!(
                window.frame, window.from,
                "start from the destination transfer frame"
            );
            assert!(window.frame.origin.y >= screens[target].origin.y);
            assert!(window.frame.origin.y < screens[target].max().y);
            let wsid = reactor.state.windows.window(wid).unwrap().info.sys_id.unwrap();
            reactor.handle_event(Event::WindowServerAppeared(
                wsid,
                spaces[source],
                super::super::SpaceEventKind::User,
            ));
            assert_eq!(reactor.assigned_space_for_window_id(wid), Some(spaces[target]));
            for (index, space) in spaces.into_iter().enumerate() {
                let gaps = reactor.config.settings.layout.gaps.clone();
                let layout = reactor.layout_manager.layout_engine.calculate_layout(
                    space,
                    screens[index],
                    &gaps,
                    Default::default(),
                );
                assert_eq!(layout.iter().any(|(id, _)| *id == wid), index == target);
            }
            let state = camera.state.clone();
            for message in queued {
                reactor.animation_tx.as_ref().unwrap().send(message).unwrap();
            }
            let runner = std::thread::spawn(move || AnimationManager::run(receiver));
            let deadline = Instant::now() + Duration::from_secs(2);
            while state.lock().active && Instant::now() < deadline {
                std::thread::yield_now();
            }
            assert!(!state.lock().active, "destination camera must run after Stop");
            let control = reactor.animation_tx.as_ref().unwrap().control.lock();
            assert!(!control.cancelled.contains(&wid));
            assert!(control.frames[&wid].1.origin.y < screens[target].max().y);
            drop(control);
            reactor.animation_tx.take();
            runner.join().unwrap();
            let (sender, next_receiver) = AnimationSender::channel();
            reactor.animation_tx = Some(sender);
            receiver = next_receiver;
        }
    }

    #[test]
    fn restated_space_snapshot_preserves_animation_but_topology_change_cancels_it() {
        use super::super::testing::*;
        use crate::actor::reactor::Event;

        for destroy_space in [false, true] {
            let (mut apps, mut reactor) = test_context();
            let space = SpaceId::new(1);
            let Event::SpaceStateChanged(mut snapshot) =
                space_state_event(vec![rect(0., 0., 1000., 800.)], vec![Some(space)])
            else {
                unreachable!()
            };
            reactor.handle_event(Event::SpaceStateChanged(snapshot.clone()));
            apps.make_app_and_settle(&mut reactor, 1, make_windows(1));
            let wid = WindowId::new(1, 1);
            let (sender, receiver) = AnimationSender::channel();
            let frame = rect(10., 10., 500., 400.);
            sender
                .control
                .lock()
                .frames
                .insert(wid, (reactor.app_manager.apps[&1].handle.clone(), frame));
            let control = Arc::clone(&sender.control);
            reactor.animation_tx = Some(sender);
            for revision in [
                snapshot.revision,
                snapshot.revision.saturating_sub(1),
                snapshot.revision + 1,
            ] {
                let mut restated = snapshot.clone();
                restated.revision = revision;
                reactor.handle_event(Event::SpaceStateChanged(restated));
                assert!(control.lock().frames.contains_key(&wid));
                assert!(
                    receiver
                        .commands
                        .try_iter()
                        .all(|message| !matches!(message, Message::Stop(_)))
                );
            }
            snapshot.revision += 2;
            if destroy_space {
                snapshot.destroyed_spaces.insert(space);
            } else {
                snapshot.screens[0].frame.size.width += 100.;
            }
            reactor.handle_event(Event::SpaceStateChanged(snapshot));
            assert!(!control.lock().frames.contains_key(&wid));
            assert!(
                receiver.commands.try_iter().any(|message| matches!(message, Message::Stop(_)))
            );
        }
    }

    #[test]
    fn cancellation_discards_pending_frames_and_does_not_replay_the_target() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let wid = WindowId::new(1, 1);
        let (sender, commands_rx) = AnimationSender::channel();
        let runner = std::thread::spawn(move || AnimationManager::run(commands_rx));
        sender
            .send(Message::Replace(animation(
                &handle,
                wid,
                rect(0.0, 0.0, 10.0, 10.0),
                rect(100.0, 50.0, 10.0, 10.0),
            )))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        // Leave the display wake outstanding so cancellation must discard it.
        while !sender
            .control
            .lock()
            .frames
            .get(&wid)
            .is_some_and(|(_, frame)| frame.origin.x > 0.0)
            && Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        let frames = sender.cancel(vec![wid]);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, wid);
        assert!(frames[0].1.origin.x > 0.0 && frames[0].1.origin.x < 100.0);
        drop(sender);
        runner.join().unwrap();
        let requests = collect_requests(&mut rx);
        assert!(requests.iter().any(
            |r| matches!(r, Observed::Request(Request::CancelWindowAnimation(id, _, _)) if *id == wid)
        ));
        assert!(
            requests.iter().all(|r| matches!(
                r,
                Observed::Request(
                    Request::BeginWindowAnimation(_, _) | Request::CancelWindowAnimation(..)
                )
            )),
            "cancelled frames and the target cannot be replayed: {requests:?}"
        );
    }

    #[test]
    fn modifier_grab_anchors_motion_to_the_cancelled_presented_frame() {
        use super::super::testing::*;
        use crate::actor::drag::{DragMotion, MouseButton};
        use crate::actor::reactor::Event;
        use crate::common::config::MouseAction;

        let (mut apps, mut reactor) = test_context();
        let space = SpaceId::new(1);
        apps.make_app_and_settle_on_screen(
            &mut reactor,
            rect(0., 0., 1000., 1000.),
            space,
            1,
            make_windows(1),
        );
        let wid = WindowId::new(1, 1);
        let target = rect(500., 0., 500., 800.);
        let presented = rect(200., 0., 500., 800.);
        reactor.state.windows.window_mut(wid).unwrap().frame_monotonic = target;
        let wsid = reactor.state.windows.window(wid).unwrap().info.sys_id.unwrap();
        let (handle, mut rx) = AppThreadHandle::channel();
        reactor.app_manager.apps.get_mut(&1).unwrap().handle = handle.clone();
        let (sender, _receiver) = AnimationSender::channel();
        sender.control.lock().frames.insert(wid, (handle, presented));
        reactor.animation_tx = Some(sender);
        let start = reactor.dispatch_workflow(Event::ModifierMouseDown {
            button: MouseButton::Left,
            point: presented.mid(),
            window: Some(wsid),
            action: MouseAction::Move,
        });
        reactor.apply_event_outcome(start.unwrap());
        collect_requests(&mut rx);
        let moved = reactor
            .dispatch_workflow(Event::DragMotion(DragMotion {
                point: CGPoint::new(presented.mid().x + 1., presented.mid().y),
            }))
            .unwrap();
        reactor.apply_event_outcome(moved);
        let requests = collect_requests(&mut rx);
        assert!(
            matches!(requests.as_slice(), [Observed::Frame { wid: id, frame, .. }]
                if *id == wid && *frame == rect(201., 0., 500., 800.)),
            "the drag must continue from the presented frame: {requests:?}"
        );
    }

    #[test]
    fn replacement_uses_last_animated_frame_for_continuing_windows() {
        let (tx, mut rx) = crate::actor::channel();
        let handle = AppThreadHandle::new_for_test(tx);
        let wid = WindowId::new(1, 1);
        let first = animation(
            &handle,
            wid,
            rect(0.0, 0.0, 10.0, 10.0),
            rect(50.0, 60.0, 10.0, 10.0),
        );
        let second = animation(
            &handle,
            wid,
            rect(50.0, 60.0, 10.0, 10.0),
            rect(80.0, 90.0, 10.0, 10.0),
        );

        let mut manager = AnimationManager::new();
        manager.handle_message(Message::Replace(first));
        assert!(matches!(
            collect_requests(&mut rx).as_slice(),
            [Observed::Request(Request::BeginWindowAnimation(req_wid, _))] if *req_wid == wid
        ));

        manager.tick_at(transition_state(&manager).unwrap().started + Duration::from_millis(10));
        let active = transition_state(&manager).unwrap();
        let continuing_frame = active.animation.windows[0].frame;
        assert_animation_pos(&collect_requests(&mut rx)[0], wid, continuing_frame.origin);

        manager.handle_message(Message::Replace(second));
        assert!(collect_requests(&mut rx).is_empty());

        let resumed_start = transition_state(&manager).unwrap().animation.windows[0].from;
        assert_eq!(resumed_start, continuing_frame);

        // The presenter publishes immediately after a replacement, before the
        // next display tick. Queries and subsequent layouts must see the last
        // displayed frame rather than the new command's stale starting frame.
        let mut control = PresenterControl::default();
        manager.publish_frames(&mut control, true);
        assert_eq!(control.frame(wid, CGRect::ZERO), continuing_frame);

        manager.tick_at(transition_state(&manager).unwrap().started + Duration::from_millis(10));
        let next = collect_requests(&mut rx);
        let Observed::Frame { frame, .. } = next[0] else {
            panic!("frame");
        };
        assert!(frame.origin.x > resumed_start.origin.x);
        assert!(frame.origin.y > resumed_start.origin.y);
    }

    fn animation_contains(manager: &AnimationManager, wid: WindowId) -> bool {
        transition_state(manager).is_some_and(|a| a.animation.windows.iter().any(|w| w.wid == wid))
    }

    #[test]
    fn replacement_only_restarts_changed_windows() {
        let (tx, mut rx) = crate::actor::channel();
        let handle = AppThreadHandle::new_for_test(tx);
        let wid1 = WindowId::new(1, 1);
        let wid2 = WindowId::new(1, 2);
        let wid3 = WindowId::new(1, 3);
        let mut first = empty_animation();
        first.add_window(
            &handle,
            wid1,
            rect(0.0, 0.0, 10.0, 10.0),
            rect(50.0, 60.0, 10.0, 10.0),
            TransactionId::default(),
        );
        first.add_window(
            &handle,
            wid2,
            rect(10.0, 0.0, 10.0, 10.0),
            rect(60.0, 60.0, 10.0, 10.0),
            TransactionId::default(),
        );
        let mut second = empty_animation();
        second.add_window(
            &handle,
            wid1,
            rect(50.0, 60.0, 10.0, 10.0),
            rect(80.0, 90.0, 10.0, 10.0),
            TransactionId::default(),
        );
        second.add_window(
            &handle,
            wid3,
            rect(20.0, 0.0, 10.0, 10.0),
            rect(90.0, 90.0, 10.0, 10.0),
            TransactionId::default(),
        );

        let mut manager = AnimationManager::new();
        manager.handle_message(Message::Replace(first));
        assert_eq!(collect_requests(&mut rx).len(), 2);
        manager.handle_message(Message::Replace(second));

        let requests = collect_requests(&mut rx);
        assert_eq!(requests.len(), 1);
        assert!(
            matches!(requests[0], Observed::Request(Request::BeginWindowAnimation(req_wid, _)) if req_wid == wid3)
        );
        assert!(animation_contains(&manager, wid2));

        let carried = transition_state(&manager)
            .unwrap()
            .animation
            .windows
            .iter()
            .find(|w| w.wid == wid2)
            .unwrap();
        assert_eq!(carried.to, rect(60.0, 60.0, 10.0, 10.0));
    }

    #[test]
    fn replacement_does_not_carry_over_explicitly_handled_windows() {
        let (tx, mut rx) = crate::actor::channel();
        let handle = AppThreadHandle::new_for_test(tx);
        let wid1 = WindowId::new(1, 1);
        let wid2 = WindowId::new(1, 2);
        let mut first = empty_animation();
        first.add_window(
            &handle,
            wid1,
            rect(0.0, 0.0, 10.0, 10.0),
            rect(50.0, 60.0, 10.0, 10.0),
            TransactionId::default(),
        );
        first.add_window(
            &handle,
            wid2,
            rect(10.0, 0.0, 10.0, 10.0),
            rect(60.0, 60.0, 10.0, 10.0),
            TransactionId::default(),
        );
        let mut second = empty_animation();
        second.add_window(
            &handle,
            wid1,
            rect(50.0, 60.0, 10.0, 10.0),
            rect(80.0, 90.0, 10.0, 10.0),
            TransactionId::default(),
        );
        second.mark_handled(wid2);

        let mut manager = AnimationManager::new();
        manager.handle_message(Message::Replace(first));
        let _ = collect_requests(&mut rx);
        manager.handle_message(Message::Replace(second));

        assert!(!animation_contains(&manager, wid2));
    }

    #[test]
    fn skip_to_end_finishes_active_animation_and_applies_new_layout() {
        let (tx, mut rx) = crate::actor::channel();
        let handle = AppThreadHandle::new_for_test(tx);
        let wid = WindowId::new(1, 1);
        let first = animation(
            &handle,
            wid,
            rect(0.0, 0.0, 10.0, 10.0),
            rect(50.0, 60.0, 10.0, 10.0),
        );
        let second = animation(
            &handle,
            wid,
            rect(50.0, 60.0, 10.0, 10.0),
            rect(80.0, 90.0, 10.0, 10.0),
        );

        let mut manager = AnimationManager::new();
        manager.handle_message(Message::Replace(first));
        manager.handle_message(Message::SkipToEnd(second));

        let requests = collect_requests(&mut rx);
        assert_eq!(requests.len(), 4);
        assert!(
            matches!(requests[0], Observed::Request(Request::BeginWindowAnimation(req_wid, _)) if req_wid == wid)
        );
        assert_animation_frame(&requests[1], wid, rect(50.0, 60.0, 10.0, 10.0));
        assert!(
            matches!(requests[2], Observed::Request(Request::EndWindowAnimation(req_wid, _)) if req_wid == wid)
        );
        assert_set_window_frame(&requests[3], wid, rect(80.0, 90.0, 10.0, 10.0));
    }

    #[test]
    fn unadmitted_native_geometry_cannot_arrange_another_window() {
        use super::super::testing::*;
        use crate::actor::reactor::{Event as ReactorEvent, Requested};
        use crate::model::window_store::ClaimOwner;
        use crate::sys::event::MouseState;

        let rect = |width| CGRect::new(CGPoint::new(10., 40.), CGSize::new(width, 600.));
        for admission in [
            "transient",
            "excluded",
            "pending",
            "minimized",
            "invalidated",
            "claimed",
        ] {
            let (mut apps, mut reactor) = test_context();
            let space = SpaceId::new(1);
            reactor.handle_event(space_state_event(
                vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.))],
                vec![Some(space)],
            ));
            let mut windows = make_windows(2);
            if admission == "transient" {
                windows[1].ax_role = Some("AXWindow".into());
                windows[1].ax_subrole = Some("AXDialog".into());
                windows[1].is_resizable = false;
            }
            apps.make_app_and_settle(&mut reactor, 1, windows);
            let wid = WindowId::new(1, 1);
            let panel = WindowId::new(1, 2);
            match admission {
                "excluded" => {
                    reactor.state.windows.window_mut(panel).unwrap().manage_override = Some(false)
                }
                "pending" => {
                    reactor.state.windows.window_mut(panel).unwrap().is_manageable = false;
                    reactor.state.windows.remove_window_assignment(panel);
                }
                "minimized" => {
                    reactor.state.windows.observe_minimized(panel);
                }
                "invalidated" => reactor.state.windows.invalidate_ax_identity(panel),
                "claimed" => reactor.state.windows.insert_claim(
                    panel,
                    ClaimOwner(10),
                    wm_protocol::WindowClaimFlags::empty(),
                ),
                _ => {}
            }
            assert!(!reactor.state.windows.is_admitted(panel), "{admission}");
            let assignment = reactor.state.windows.workspace_for_window(panel);
            let claimed_assignment =
                reactor.state.windows.claim(panel).map(|claim| claim.workspace());
            let handle = reactor.app_manager.apps[&1].handle.clone();
            let (sender, receiver) = AnimationSender::channel();
            sender.control.lock().frames.insert(wid, (handle.clone(), rect(750.)));
            reactor.animation_tx = Some(sender);
            let camera = motion_camera(&handle, rect(500.), rect(900.));
            reactor.presentations.insert(space, ViewportHandle {
                identity: camera.identity,
                state: camera.state,
                windows: vec![wid],
                headless: None,
                hover: HoverPolicy::FollowPointer,
            });
            let mut changed = reactor.state.windows.window(panel).unwrap().frame_monotonic;
            changed.size.width += 1.;
            for frame in [
                changed,
                CGRect::new(CGPoint::new(2000., 100.), changed.size),
            ] {
                let outcome = reactor
                    .dispatch_workflow(ReactorEvent::WindowFrameChanged(
                        panel,
                        frame,
                        None,
                        Requested(false),
                        Some(MouseState::Up),
                    ))
                    .unwrap();
                assert_eq!(
                    outcome.arrange.passes, 0,
                    "{admission} cannot arrange a managed window"
                );
                assert!(!outcome.arrange.is_resize);
                assert!(outcome.layout_events.is_empty());
                reactor.apply_event_outcome(outcome);
                assert_eq!(
                    reactor.state.windows.window(panel).unwrap().frame_monotonic,
                    frame
                );
                assert_eq!(reactor.state.windows.workspace_for_window(panel), assignment);
                assert_eq!(
                    reactor.state.windows.claim(panel).map(|claim| claim.workspace()),
                    claimed_assignment
                );
                assert!(!reactor.state.windows.is_admitted(panel));
                assert!(
                    reactor.animation_tx.as_ref().unwrap().control.lock().frames.contains_key(&wid)
                );
                assert!(
                    receiver.commands.try_iter().next().is_none(),
                    "unrelated native animation cannot be replaced or stopped"
                );
            }
        }
    }
}
