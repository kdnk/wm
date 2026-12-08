// Modified by kdnk for wm on 2026-11-14. Original attribution is preserved in LICENSE.
//! One recognizer per physical device; semantic lifecycle and latest motion.
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use multitouch::{GestureEndReason, GestureEvent, GesturePhase, GestureRecognizer, GestureTypes};
use objc2_core_foundation::{CGPoint, CGRect};
use objc2_core_graphics::CGEvent;
use parking_lot::Mutex;

use crate::actor::reactor::{Event, Sender};
use crate::common::config::{Config, HapticPattern, SwipeAxis};
use crate::sys::dispatch::{DispatchExt, gesture_deadline_queue};
use crate::sys::geometry::CGRectExt;
use crate::sys::gesture::{Owner, Ownership};
use crate::sys::screen::SpaceId;

#[derive(Clone, Copy, Debug)]
pub struct Motion {
    pub session: u64,
    /// Cumulative working-area widths (normalized touch travel times sensitivity).
    pub total_x: f64,
    pub timestamp: Duration,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ActionConfig {
    fingers: usize,
    axis: SwipeAxis,
    pub invert: bool,
    tolerance: f64,
    threshold: f64,
    pub scrolling: bool,
    pub propagate: bool,
    pub boundary_threshold: f64,
    pub animate: Option<bool>,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    scroll: Option<ActionConfig>,
    workspace: Option<ActionConfig>,
    consume: bool,
    skip_empty: Option<bool>,
    haptic: Option<HapticPattern>,
}
impl Settings {
    pub fn new(config: &Config) -> Self {
        let g = &config.settings.gestures;
        let s = &config.settings.layout.scrolling.gestures;
        let tolerance = |x: f64| {
            let fraction = if x > 1.0 { x / 100.0 } else { x };
            fraction.clamp(0.0, 1.0)
        };
        Self {
            consume: g.consume_dock_swipe,
            skip_empty: Some(g.skip_empty),
            haptic: g.haptics_enabled.then_some(g.haptic_pattern),
            workspace: g.enabled.then_some(ActionConfig {
                fingers: g.fingers.max(1),
                axis: g.swipe_axis,
                invert: match g.swipe_axis {
                    SwipeAxis::Horizontal => g.invert_horizontal_swipe,
                    SwipeAxis::Vertical => g.invert_vertical_swipe,
                },
                tolerance: tolerance(g.swipe_vertical_tolerance),
                threshold: g.distance_pct.clamp(0.01, 1.0),
                scrolling: false,
                propagate: false,
                boundary_threshold: 0.0,
                animate: None,
            }),
            scroll: s.enabled.then_some(ActionConfig {
                fingers: s.fingers.max(1),
                axis: SwipeAxis::Horizontal,
                invert: s.invert_horizontal,
                tolerance: tolerance(s.vertical_tolerance),
                threshold: 0.0,
                scrolling: true,
                propagate: s.propagate_to_workspace_swipe,
                boundary_threshold: s.workspace_switch_threshold.max(0.0),
                animate: None,
            }),
        }
    }

    pub fn enabled(self) -> bool { self.scroll.is_some() || self.workspace.is_some() }

    fn accepts_count(self, fingers: usize) -> bool {
        self.scroll.into_iter().chain(self.workspace).any(|a| a.fingers == fingers)
    }

    fn action_for(self, scrolling_available: bool, fingers: usize) -> Option<ActionConfig> {
        self.routes_for(scrolling_available, fingers).first()
    }

    fn routes_for(self, scrolling_available: bool, fingers: usize) -> Routes {
        let workspace = self.workspace.filter(|a| a.fingers == fingers);
        Routes {
            horizontal: self
                .scroll
                .filter(|a| scrolling_available && a.fingers == fingers)
                .or_else(|| workspace.filter(|a| a.axis == SwipeAxis::Horizontal)),
            vertical: workspace.filter(|a| a.axis == SwipeAxis::Vertical),
        }
    }
}

#[derive(Clone, Copy)]
struct Routes {
    horizontal: Option<ActionConfig>,
    vertical: Option<ActionConfig>,
}
impl Routes {
    fn first(self) -> Option<ActionConfig> { self.horizontal.or(self.vertical) }

    fn action(self, axis: SwipeAxis) -> Option<ActionConfig> {
        match axis {
            SwipeAxis::Horizontal => self.horizontal,
            SwipeAxis::Vertical => self.vertical,
        }
    }
}
#[derive(Clone, Debug)]
pub struct Context {
    pub session: u64,
    pub epoch: u64,
    pub space: SpaceId,
    pub action: ActionConfig,
    pub consume: bool,
    pub skip_empty: Option<bool>,
    pub haptic: Option<HapticPattern>,
    pub started: Duration,
}
#[derive(Clone, Debug)]
pub enum Lifecycle {
    Begin {
        context: Context,
        control: Control,
    },
    End {
        sample: Motion,
        cancelled: bool,
    },
    Workspace {
        context: Context,
        next: bool,
        control: Control,
    },
    Reset,
}
#[derive(Debug)]
struct Routing {
    epoch: u64,
    next_session: u64,
    ui_session: u64,
    settings: Settings,
    enabled: bool,
    screens: Vec<(CGRect, SpaceId, bool)>,
}
const MOTION_RING_CAPACITY: usize = 64;

#[derive(Clone, Debug)]
pub struct Control {
    routing: Arc<Mutex<Routing>>,
    motion: Arc<Mutex<VecDeque<Motion>>>,
    owner: Arc<Mutex<Ownership>>,
    stop: Arc<AtomicBool>,
}
impl Control {
    pub fn publish(&self, motion: Motion) {
        let mut ring = self.motion.lock();
        if ring.back().is_some_and(|last| last.session != motion.session) {
            ring.clear();
        }
        if let Some(last) = ring.back_mut()
            && last.timestamp == motion.timestamp
        {
            *last = motion;
            return;
        }
        if ring.len() == MOTION_RING_CAPACITY {
            ring.pop_front();
        }
        ring.push_back(motion);
    }

    pub fn latest(&self, session: u64) -> Option<Motion> {
        self.motion.lock().iter().rev().find(|m| m.session == session).copied()
    }

    pub fn drain_since(&self, session: u64, after: Duration, out: &mut Vec<Motion>) {
        out.clear();
        let ring = self.motion.lock();
        for &m in ring.iter() {
            if m.session == session && m.timestamp > after {
                out.push(m);
            }
        }
    }

    pub fn new(config: &Config) -> Self {
        Self {
            routing: Arc::new(Mutex::new(Routing {
                epoch: 0,
                next_session: 0,
                ui_session: 0,
                settings: Settings::new(config),
                enabled: false,
                screens: Vec::new(),
            })),
            motion: Arc::new(Mutex::new(VecDeque::with_capacity(MOTION_RING_CAPACITY))),
            owner: Arc::default(),
            stop: Arc::default(),
        }
    }

    pub fn ownership_guard(&self) -> parking_lot::MutexGuard<'_, Ownership> { self.owner.lock() }

    fn claim(&self, context: &Context) -> bool {
        let routing = self.routing.lock();
        if routing.epoch != context.epoch || !routing.enabled {
            return false;
        }
        let mut owner = self.owner.lock();
        if (owner.session == context.session && owner.owner == Owner::System)
            || (context.consume && owner.dock_owner == Some(Owner::System))
        {
            return false;
        }
        *owner = Ownership {
            session: context.session,
            owner: Owner::Wm,
            consume: context.consume,
            touching: true,
            dock_owner: owner.dock_owner,
        };
        true
    }

    pub fn valid(&self, epoch: u64) -> bool {
        let r = self.routing.lock();
        r.epoch == epoch && r.enabled
    }

    pub fn configure(
        &self,
        settings: Settings,
        enabled: bool,
        screens: Vec<(CGRect, SpaceId, bool)>,
    ) {
        let mut r = self.routing.lock();
        r.settings = settings;
        r.enabled = enabled;
        r.screens = screens;
    }

    pub fn retire_session(&self, epoch: u64, session: u64) {
        let mut r = self.routing.lock();
        let mut o = self.owner.lock();
        if r.epoch == epoch && o.session == session {
            r.epoch += 1;
            *o = Ownership::default();
            r.ui_session = 0;
        }
    }

    pub fn reset(&self, tx: &Sender) {
        let mut routing = self.routing.lock();
        routing.epoch += 1;
        *self.owner.lock() = Ownership::default();
        routing.ui_session = 0;
        drop(routing);
        tx.send(Event::Gesture(Lifecycle::Reset));
    }

    pub fn stop(&self, tx: &Sender) {
        self.stop.store(true, Ordering::Release);
        self.reset(tx);
    }

    fn begin(&self, time: Duration, fingers: usize) -> Option<DeviceSession> {
        let epoch = {
            let r = self.routing.lock();
            if !r.enabled || r.ui_session != 0 || !r.settings.accepts_count(fingers) {
                return None;
            }
            r.epoch
        };
        // Exactly one cursor lookup per candidate count, outside the routing lock.
        let event = CGEvent::new(None)?;
        self.begin_at(time, fingers, CGEvent::location(Some(&event)), epoch)
    }

    fn begin_at(
        &self,
        time: Duration,
        fingers: usize,
        point: CGPoint,
        epoch: u64,
    ) -> Option<DeviceSession> {
        let mut r = self.routing.lock();
        if !r.enabled || r.ui_session != 0 || r.epoch != epoch {
            return None;
        }
        // CGEvent locations and ScreenInfo frames both use Quartz coordinates.
        let &(_, space, scrolling_available) =
            r.screens.iter().find(|(frame, _, _)| frame.contains(point))?;
        let settings = r.settings;
        let action = settings.action_for(scrolling_available, fingers)?;
        r.next_session += 1;
        r.ui_session = r.next_session;
        Some(DeviceSession::new(
            Context {
                session: r.next_session,
                epoch,
                space,
                action,
                consume: settings.consume,
                skip_empty: settings.skip_empty,
                haptic: settings.haptic,
                started: time,
            },
            settings,
            scrolling_available,
        ))
    }

    pub fn start(&self, tx: Sender) -> multitouch::Monitor {
        let control = self.clone();
        let origin = Instant::now();
        let monitor = multitouch::Monitor::with_device_handler(move |_| {
            let state = Arc::new(Mutex::new(DeviceInput {
                session: None,
                control: control.clone(),
                tx: tx.clone(),
                origin,
                last_count: 0,
            }));
            move |event| DeviceInput::deliver(&state, event)
        });
        if !monitor.start() {
            tracing::warn!("Multitouch monitor unavailable");
        }
        monitor
    }
}

/// A quarter-pad drag moves one working-area width, independent of column size.
const SCROLL_SENSITIVITY: f64 = 4.0;
const VERTICAL_INTENT_DISTANCE: f64 = 0.03;
const HORIZONTAL_INTENT_MARGIN: f64 = 0.01;
const STATIONARY_BREAKOUT: f64 = 0.00025;
const STATIONARY_REENTER: f64 = 0.00015;
const STATIONARY_REENTER_DURATION: Duration = Duration::from_millis(40);
fn swipe_recognizer(fingers: usize) -> GestureRecognizer {
    let mut recognizer = GestureRecognizer::new(fingers)
        .with_exact_finger_count(true)
        .with_gesture_types(GestureTypes::SWIPE);
    recognizer.minimum_swipe_translation = 0.003;
    recognizer
}
struct DeviceSession {
    context: Context,
    routes: Routes,
    alternate: Option<Routes>,
    max_fingers: usize,
    recognizer: GestureRecognizer,
    owner: Owner,
    blocked: bool,
    active: bool,
    claim_x: f64,
    accepted_raw_x: f64,
    stationary: bool,
    still_since: Option<Duration>,
    sample: Motion,
    max_contacts: usize,
    lifting: Option<Duration>,
}
impl DeviceSession {
    fn new(context: Context, settings: Settings, scrolling_available: bool) -> Self {
        let max_fingers = settings
            .scroll
            .map_or(0, |a| a.fingers)
            .max(settings.workspace.map_or(0, |a| a.fingers));
        let alternate = if context.action.scrolling {
            settings.workspace
        } else {
            settings.scroll.filter(|_| scrolling_available)
        }
        .filter(|a| a.fingers != context.action.fingers)
        .map(|a| settings.routes_for(scrolling_available, a.fingers));
        Self {
            recognizer: swipe_recognizer(context.action.fingers),
            routes: settings.routes_for(scrolling_available, context.action.fingers),
            sample: Motion {
                session: context.session,
                total_x: 0.0,
                timestamp: context.started,
            },
            context,
            alternate,
            max_fingers,
            owner: Owner::Undecided,
            blocked: false,
            active: false,
            claim_x: 0.0,
            accepted_raw_x: 0.0,
            stationary: true,
            still_since: None,
            max_contacts: 0,
            lifting: None,
        }
    }

    fn end(&mut self, tx: &Sender, cancelled: bool, timestamp: Duration) {
        if self.active {
            // Preserve the last full-contact timestamp across staggered lifts so
            // velocity is not diluted by partial-lift frames.
            if cancelled || self.lifting.is_none() {
                self.sample.timestamp = timestamp;
            }
            tx.send(Event::Gesture(Lifecycle::End { sample: self.sample, cancelled }));
            self.active = false;
        }
        // Ownership persists to suppress native delivery through its actual end.
        self.blocked = true;
        self.lifting = None;
    }

    /// Semantic end is idempotent, including after a recognizer topology end/timeout.
    fn frame(
        &mut self,
        contacts: &[multitouch::Contact],
        count: usize,
        time: Duration,
        tx: &Sender,
        control: &Control,
    ) {
        if !control.valid(self.context.epoch) {
            self.end(tx, true, time);
            self.owner = Owner::System;
        }
        if self.lifting.is_some_and(|deadline| time >= deadline) {
            self.end(tx, true, time);
        }
        if count == 0 {
            self.end(tx, false, time);
            return;
        }
        if self.lifting.is_some() {
            if count >= self.recognizer.required_finger_count {
                self.end(tx, true, time);
            }
            return;
        }
        if self.blocked || self.owner == Owner::System {
            return;
        }
        if self.owner == Owner::Wm && count < self.recognizer.required_finger_count {
            // Real lifts are staggered. Freeze the last complete frame while
            // waiting briefly for full lift; persistent topology changes cancel.
            self.blocked = true;
            self.lifting = Some(time + Duration::from_millis(50));
            return;
        }
        if self.owner == Owner::Undecided {
            if count < self.max_contacts || count > self.max_fingers {
                self.end(tx, true, time);
                self.owner = Owner::System;
                return;
            }
            self.max_contacts = count;
            if let Some(routes) = self.alternate.filter(|r| r.first().unwrap().fingers == count) {
                self.alternate = None;
                self.routes = routes;
                let action = routes.first().unwrap();
                self.context.action = action;
                self.recognizer = swipe_recognizer(action.fingers);
            }
        }
        // Below the configured count, only topology/lift bookkeeping matters.
        if count < self.recognizer.required_finger_count {
            return;
        }
        let Some(event) = self.recognizer.process(contacts) else {
            return;
        };
        if let GestureEvent::Swipe(swipe) = event {
            match swipe.phase {
                GesturePhase::Began | GesturePhase::Changed => {
                    let x = f64::from(swipe.translation.x);
                    let y = f64::from(swipe.translation.y);
                    if self.owner == Owner::Undecided {
                        let distance = x.abs().max(y.abs());
                        let axis = if x.abs() > y.abs() {
                            SwipeAxis::Horizontal
                        } else if y.abs() > x.abs() {
                            SwipeAxis::Vertical
                        } else {
                            return;
                        };
                        let Some(action) = self.routes.action(axis) else {
                            if distance >= VERTICAL_INTENT_DISTANCE {
                                self.owner = Owner::System;
                            }
                            return;
                        };
                        let perpendicular = match axis {
                            SwipeAxis::Horizontal => y,
                            SwipeAxis::Vertical => x,
                        };
                        if let Some(vertical) = self.routes.vertical
                            && distance < VERTICAL_INTENT_DISTANCE.min(vertical.threshold)
                        {
                            let clear_scroll = action.scrolling
                                && x.abs() - y.abs() >= HORIZONTAL_INTENT_MARGIN
                                && y.abs() <= action.tolerance;
                            if !clear_scroll {
                                return;
                            }
                        }
                        self.context.action = action;
                        let c = &self.context;
                        if perpendicular.abs() > action.tolerance {
                            self.owner = Owner::System;
                        } else if control.claim(c) {
                            self.owner = Owner::Wm;
                            tracing::debug!(session = c.session, space = ?c.space, scrolling = c.action.scrolling, fingers = c.action.fingers, "gesture claimed");
                            if c.action.scrolling {
                                self.claim_x = x;
                                self.accepted_raw_x = x;
                                self.stationary = true;
                                self.still_since = None;
                                self.active = true;
                                let mut context = c.clone();
                                context.started = time;
                                tx.send(Event::Gesture(Lifecycle::Begin {
                                    context,
                                    control: control.clone(),
                                }));
                            }
                        } else {
                            self.owner = Owner::System;
                        }
                    }
                    if self.owner != Owner::Wm {
                        return;
                    }
                    let c = &self.context;
                    let sign = if c.action.invert { -1.0 } else { 1.0 };
                    if c.action.scrolling {
                        let dx_raw = (x - self.accepted_raw_x).abs();
                        if self.stationary {
                            if dx_raw >= STATIONARY_BREAKOUT {
                                self.stationary = false;
                                self.still_since = None;
                                self.accepted_raw_x = x;
                                self.sample.total_x =
                                    (x - self.claim_x) * SCROLL_SENSITIVITY * sign;
                            }
                        } else if dx_raw < STATIONARY_REENTER {
                            let since = *self.still_since.get_or_insert(time);
                            if time.saturating_sub(since) >= STATIONARY_REENTER_DURATION {
                                self.stationary = true;
                                self.still_since = None;
                            } else {
                                self.sample.total_x =
                                    (x - self.claim_x) * SCROLL_SENSITIVITY * sign;
                            }
                        } else {
                            self.still_since = None;
                            self.accepted_raw_x = x;
                            self.sample.total_x = (x - self.claim_x) * SCROLL_SENSITIVITY * sign;
                        }
                        self.sample.timestamp = time;
                        control.publish(self.sample);
                    } else {
                        self.sample.total_x = x * SCROLL_SENSITIVITY * sign;
                        self.sample.timestamp = time;
                        let travel = match c.action.axis {
                            SwipeAxis::Horizontal => -x,
                            SwipeAxis::Vertical => y,
                        };
                        if travel.abs() >= c.action.threshold {
                            self.blocked = true;
                            tx.send(Event::Gesture(Lifecycle::Workspace {
                                context: c.clone(),
                                next: (travel > 0.0) != c.action.invert,
                                control: control.clone(),
                            }));
                        }
                    }
                }
                GesturePhase::Ended(reason) => self.end(
                    tx,
                    !matches!(reason, GestureEndReason::Lifted | GestureEndReason::TimedOut),
                    time,
                ),
                GesturePhase::Cancelled | GesturePhase::Failed => self.end(tx, true, time),
                _ => {}
            }
        } else if let GestureEvent::UnresolvedEnded(_) = event {
            self.end(tx, true, time);
            self.owner = Owner::System;
        }
    }
}
/// One state per physical device. The native subscription serializes contact
/// deliveries; this lock also synchronizes the single delayed lift callback.
/// CGEventTap only reads `Control::owner`, never this state or the recognizer.
struct DeviceInput {
    session: Option<DeviceSession>,
    control: Control,
    tx: Sender,
    origin: Instant,
    last_count: usize,
}
impl DeviceInput {
    fn deliver(state: &Arc<Mutex<Self>>, event: multitouch::ContactEvent<'_>) {
        let mut input = state.lock();
        let time = input.origin.elapsed();
        let contacts = match event {
            multitouch::ContactEvent::Stopped => {
                input.finish(true, time);
                return;
            }
            multitouch::ContactEvent::Reset => {
                let Self { session, control, tx, .. } = &mut *input;
                if let Some(s) = session {
                    s.end(tx, true, time);
                    s.owner = Owner::System;
                    control.retire_session(s.context.epoch, s.sample.session);
                }
                return;
            }
            multitouch::ContactEvent::Frame(contacts) => contacts,
        };
        if input.control.stop.load(Ordering::Acquire) || input.tx.is_closed() {
            input.finish(true, time);
            return;
        }
        let count = contacts.iter().filter(|c| !c.is_palm() && c.state().is_active()).count();
        let count_changed = count != input.last_count;
        if !count_changed
            && input
                .session
                .as_ref()
                .is_some_and(|s| !s.active && count < s.recognizer.required_finger_count)
        {
            return;
        }
        input.last_count = count;
        if count == 0 {
            input.finish(false, time);
            return;
        }
        if input.session.is_none() && count_changed {
            input.session = input.control.begin(time, count);
        }
        let Self { session, tx, control, .. } = &mut *input;
        let Some(s) = session else { return };
        let prior_lift = s.lifting;
        s.frame(contacts, count, time, tx, control);
        {
            let routing = control.routing.lock();
            if routing.ui_session == s.sample.session
                && routing.epoch == s.context.epoch
                && routing.enabled
            {
                let consume = s.context.consume
                    && (count == s.recognizer.required_finger_count || s.owner == Owner::Wm);
                let mut owner = control.owner.lock();
                if owner.session == s.sample.session && owner.owner == Owner::System {
                    s.owner = Owner::System;
                }
                *owner = Ownership {
                    session: s.sample.session,
                    owner: s.owner,
                    consume,
                    touching: true,
                    dock_owner: owner.dock_owner,
                };
            }
        }
        if prior_lift != s.lifting
            && let Some(deadline) = s.lifting
        {
            let weak = Arc::downgrade(state);
            let session = s.sample.session;
            let delay = deadline.saturating_sub(time).as_nanos() as i64;
            gesture_deadline_queue().after_f_s(
                dispatchr::time::Time::new_after(dispatchr::time::Time::NOW, delay),
                (weak, session, deadline),
                |(state, session, deadline)| {
                    if let Some(state) = state.upgrade() {
                        state.lock().expire_lift(session, deadline);
                    }
                },
            );
        }
    }

    fn expire_lift(&mut self, session: u64, deadline: Duration) {
        let Some(s) = &mut self.session else { return };
        if s.sample.session != session || s.lifting != Some(deadline) {
            return;
        }
        let time = self.origin.elapsed();
        if !self.control.valid(s.context.epoch) || time >= deadline {
            s.end(&self.tx, true, time);
        }
    }

    fn finish(&mut self, cancelled: bool, time: Duration) {
        if let Some(mut s) = self.session.take() {
            let expired = s.lifting.is_some_and(|deadline| time >= deadline);
            s.end(&self.tx, cancelled || expired, time);
            let mut routing = self.control.routing.lock();
            if routing.ui_session == s.sample.session {
                routing.ui_session = 0;
                let mut owner = self.control.owner.lock();
                if cancelled {
                    *owner = Ownership::default();
                } else {
                    owner.touching = false;
                    owner.dock_owner = None;
                }
            }
        }
        self.last_count = 0;
    }
}

#[cfg(test)]
mod tests {
    use multitouch::{Contact, ContactState, Finger, Hand, Point, Vector};

    use super::*;

    impl Context {
        pub fn new(
            session: u64,
            epoch: u64,
            space: SpaceId,
            candidate: (bool, usize),
            settings: Settings,
            started: Duration,
        ) -> Option<Self> {
            Some(Self {
                session,
                epoch,
                space,
                action: settings.action_for(candidate.0, candidate.1)?,
                consume: settings.consume,
                skip_empty: settings.skip_empty,
                haptic: settings.haptic,
                started,
            })
        }
    }

    #[test]
    fn inline_delivery_keeps_devices_isolated_and_removal_cancels_only_the_owner() {
        let (session, control, tx, mut rx) = setup(true);
        control.routing.lock().ui_session = 1;
        let input = Arc::new(Mutex::new(DeviceInput {
            session: Some(session),
            control: control.clone(),

            tx: tx.clone(),
            origin: Instant::now(),
            last_count: 0,
        }));
        let other = Arc::new(Mutex::new(DeviceInput {
            session: None,
            control: control.clone(),

            tx: tx.clone(),
            origin: Instant::now(),
            last_count: 0,
        }));
        DeviceInput::deliver(&input, multitouch::ContactEvent::Frame(&frame(3, 0.5, 0.5)));
        DeviceInput::deliver(&input, multitouch::ContactEvent::Frame(&frame(3, 0.6, 0.5)));
        assert!(matches!(
            rx.try_recv().unwrap().1,
            Event::Gesture(Lifecycle::Begin { .. })
        ));
        for _ in 0..100 {
            DeviceInput::deliver(&other, multitouch::ContactEvent::Frame(&frame(2, 0.1, 0.5)));
        }
        DeviceInput::deliver(&other, multitouch::ContactEvent::Stopped);
        assert_eq!(control.owner.lock().owner, Owner::Wm);
        assert!(control.owner.lock().touching);
        assert!(rx.try_recv().is_err());
        DeviceInput::deliver(&input, multitouch::ContactEvent::Stopped);
        assert!(matches!(
            rx.try_recv().unwrap().1,
            Event::Gesture(Lifecycle::End { cancelled: true, .. })
        ));
        assert!(!control.owner.lock().touching);
        assert_eq!(control.routing.lock().ui_session, 0);
        DeviceInput::deliver(&input, multitouch::ContactEvent::Stopped);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn gesture_routes_to_external_display_in_quartz_coordinates() {
        // The external display is above the built-in display in Quartz space.
        // Cocoa conversion would reject or misroute these cursor positions.
        for (point, expected_space) in [
            (CGPoint::new(400.0, -400.0), 20),
            (CGPoint::new(400.0, 400.0), 10),
        ] {
            let (_, control, _, _) = setup(true);
            let settings = control.routing.lock().settings;
            control.configure(settings, true, vec![
                (
                    CGRect::new(CGPoint::ZERO, objc2_core_foundation::CGSize::new(1440.0, 900.0)),
                    SpaceId::new(10),
                    true,
                ),
                (
                    CGRect::new(
                        CGPoint::new(0.0, -1080.0),
                        objc2_core_foundation::CGSize::new(1920.0, 1080.0),
                    ),
                    SpaceId::new(20),
                    true,
                ),
            ]);
            let session = control.begin_at(Duration::ZERO, 3, point, 0).unwrap();
            assert_eq!(session.context.space, SpaceId::new(expected_space));
            assert!(session.context.action.scrolling);
        }
    }

    #[test]
    fn ordinary_contacts_do_not_reserve_routing_before_a_gesture_candidate() {
        let (_, control, tx, mut rx) = setup_settings(true, 4, false);
        let settings = control.routing.lock().settings;
        control.configure(settings, true, vec![(
            CGRect::new(
                objc2_core_foundation::CGPoint::new(-1e9, -1e9),
                objc2_core_foundation::CGSize::new(2e9, 2e9),
            ),
            SpaceId::new(10),
            true,
        )]);
        let device = || {
            Arc::new(Mutex::new(DeviceInput {
                session: None,
                control: control.clone(),
                tx: tx.clone(),
                origin: Instant::now(),
                last_count: 0,
            }))
        };
        let a = device();
        let b = device();
        DeviceInput::deliver(&a, multitouch::ContactEvent::Frame(&frame(1, 0.5, 0.5)));
        assert!(a.lock().session.is_none());
        {
            let routing = control.routing.lock();
            assert_eq!(routing.ui_session, 0);
            assert_eq!(routing.next_session, 0);
        }
        for x in [0.5, 0.4] {
            DeviceInput::deliver(&b, multitouch::ContactEvent::Frame(&frame(3, x, 0.5)));
        }
        assert!(matches!(
            rx.try_recv().unwrap().1,
            Event::Gesture(Lifecycle::Begin { .. })
        ));
        assert_eq!(control.owner.lock().owner, Owner::Wm);
        assert_eq!(
            control.latest(control.routing.lock().ui_session).unwrap().total_x,
            0.0
        );
        DeviceInput::deliver(&b, multitouch::ContactEvent::Frame(&[]));
        assert!(matches!(
            rx.try_recv().unwrap().1,
            Event::Gesture(Lifecycle::End { cancelled: false, .. })
        ));
        DeviceInput::deliver(&a, multitouch::ContactEvent::Frame(&frame(2, 0.5, 0.5)));
        assert!(a.lock().session.is_none());
        assert_eq!(control.routing.lock().ui_session, 0);
        DeviceInput::deliver(&a, multitouch::ContactEvent::Frame(&frame(3, 0.5, 0.5)));
        {
            let input = a.lock();
            let session = input.session.as_ref().unwrap();
            assert_eq!(control.routing.lock().ui_session, session.sample.session);
        }
        for x in [0.5, 0.4] {
            DeviceInput::deliver(&a, multitouch::ContactEvent::Frame(&frame(4, x, 0.5)));
        }
        let Event::Gesture(Lifecycle::Workspace { context, .. }) = rx.try_recv().unwrap().1 else {
            panic!("four-finger workspace action");
        };
        assert_eq!(context.action.fingers, 4);
        assert!(!context.action.scrolling);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn invalid_candidate_does_not_block_four_finger_workspace_gestures() {
        for same_device in [true, false] {
            let (_, control, tx, mut rx) = setup_settings(true, 4, false);
            control.routing.lock().screens = vec![(
                CGRect::new(
                    objc2_core_foundation::CGPoint::new(-1e9, -1e9),
                    objc2_core_foundation::CGSize::new(2e9, 2e9),
                ),
                SpaceId::new(10),
                false,
            )];
            let device = || {
                Arc::new(Mutex::new(DeviceInput {
                    session: None,
                    control: control.clone(),
                    tx: tx.clone(),
                    origin: Instant::now(),
                    last_count: 0,
                }))
            };
            let a = device();
            let b = device();
            for count in [1, 2, 3, 3] {
                DeviceInput::deliver(&a, multitouch::ContactEvent::Frame(&frame(count, 0.5, 0.5)));
                assert_eq!(
                    control.routing.lock().ui_session,
                    0,
                    "invalid contacts must leave the UI session free"
                );
            }
            let target = if same_device { &a } else { &b };
            for x in [0.5, 0.4] {
                DeviceInput::deliver(target, multitouch::ContactEvent::Frame(&frame(4, x, 0.5)));
            }
            let Event::Gesture(Lifecycle::Workspace { context, .. }) = rx.try_recv().unwrap().1
            else {
                panic!("valid four-finger workspace action");
            };
            assert_eq!(context.action.fingers, 4);
            assert!(!context.action.scrolling);
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn partial_lift_deadline_cancels_without_another_contact_frame() {
        let (session, control, tx, mut rx) = setup(true);
        control.routing.lock().ui_session = 1;
        let input = Arc::new(Mutex::new(DeviceInput {
            session: Some(session),
            control,
            tx,
            origin: Instant::now(),
            last_count: 0,
        }));
        for (count, x) in [(3, 0.5), (3, 0.6), (2, 0.6)] {
            DeviceInput::deliver(&input, multitouch::ContactEvent::Frame(&frame(count, x, 0.5)));
        }
        assert!(matches!(
            rx.try_recv().unwrap().1,
            Event::Gesture(Lifecycle::Begin { .. })
        ));
        let (ended_tx, ended_rx) = std::sync::mpsc::channel();
        let receiver = std::thread::spawn(move || {
            ended_tx.send(rx.blocking_recv().unwrap().1).unwrap();
            rx
        });
        let event = ended_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(matches!(
            event,
            Event::Gesture(Lifecycle::End { cancelled: true, .. })
        ));
        let mut rx = receiver.join().unwrap();
        DeviceInput::deliver(&input, multitouch::ContactEvent::Frame(&[]));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn delayed_lift_is_stale_safe_and_reset_requires_a_full_lift() {
        for full_lift in [false, true] {
            let (mut session, control, tx, mut rx) = setup(true);
            // A deadline from the prior stroke cannot cancel this active session.
            session.active = true;
            session.lifting = Some(Duration::from_millis(50));
            control.routing.lock().ui_session = 1;
            control.owner.lock().session = 1;
            let input = Arc::new(Mutex::new(DeviceInput {
                session: Some(session),
                control: control.clone(),

                tx,
                origin: Instant::now() - Duration::from_millis(60),
                last_count: 2,
            }));
            input.lock().expire_lift(99, Duration::from_millis(50));
            input.lock().expire_lift(1, Duration::from_millis(49));
            assert!(rx.try_recv().is_err());
            if full_lift {
                DeviceInput::deliver(&input, multitouch::ContactEvent::Frame(&[]));
            } else {
                input.lock().expire_lift(1, Duration::from_millis(50));
            }
            assert!(matches!(
                rx.try_recv().unwrap().1,
                Event::Gesture(Lifecycle::End { cancelled: true, .. })
            ));
            input.lock().expire_lift(1, Duration::from_millis(50));
            if full_lift {
                assert!(input.lock().session.is_none());
                assert!(rx.try_recv().is_err());
                continue;
            }
            DeviceInput::deliver(&input, multitouch::ContactEvent::Reset);
            for x in [0.5, 0.6, 0.7] {
                DeviceInput::deliver(&input, multitouch::ContactEvent::Frame(&frame(3, x, 0.5)));
            }
            assert!(rx.try_recv().is_err());
            assert_eq!(control.owner.lock().owner, Owner::System);
            DeviceInput::deliver(&input, multitouch::ContactEvent::Frame(&[]));
            assert!(input.lock().session.is_none());
        }
    }

    fn frame(count: usize, x: f32, y: f32) -> Vec<Contact> {
        (0..count)
            .map(|i| {
                Contact::new(
                    0,
                    0.0,
                    i as i32,
                    ContactState::Touching,
                    Some(Finger::Index),
                    Some(Hand::Right),
                    Vector::new(Point::new(x + i as f32 * 0.05, y), Point::ZERO),
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    Vector::new(Point::ZERO, Point::ZERO),
                    0.0,
                )
            })
            .collect()
    }
    type Fixture = (DeviceSession, Control, Sender, crate::actor::Receiver<Event>);

    fn setup(scrolling: bool) -> Fixture { setup_settings(scrolling, 3, false) }
    fn setup_settings(scrolling: bool, workspace_fingers: usize, invert: bool) -> Fixture {
        let mut config = Config::default();
        config.settings.gestures.enabled = true;
        config.settings.gestures.swipe_axis = SwipeAxis::Horizontal;
        config.settings.gestures.fingers = workspace_fingers;
        config.settings.gestures.invert_horizontal_swipe = invert;
        config.settings.gestures.distance_pct = 0.08;
        config.settings.gestures.haptics_enabled = false;
        config.settings.layout.scrolling.gestures.enabled = scrolling;
        config.settings.layout.scrolling.gestures.fingers = 3;
        setup_config(config, scrolling, if scrolling { 3 } else { workspace_fingers })
    }

    fn setup_vertical(scrolling: bool, invert: bool) -> Fixture {
        let mut config = Config::default();
        config.settings.gestures.enabled = true;
        config.settings.gestures.swipe_axis = SwipeAxis::Vertical;
        config.settings.gestures.invert_horizontal_swipe = !invert;
        config.settings.gestures.invert_vertical_swipe = invert;
        config.settings.layout.scrolling.gestures.enabled = scrolling;
        setup_config(config, scrolling, 3)
    }

    fn setup_config(config: Config, scrolling_available: bool, fingers: usize) -> Fixture {
        let settings = Settings::new(&config);
        let control = Control::new(&config);
        control.configure(settings, true, Vec::new());
        let c = Context::new(
            1,
            0,
            SpaceId::new(10),
            (scrolling_available, fingers),
            settings,
            Duration::ZERO,
        )
        .unwrap();
        let (tx, rx) = crate::actor::channel();
        (
            DeviceSession::new(c, settings, scrolling_available),
            control,
            tx,
            rx,
        )
    }

    #[test]
    fn vertical_workspace_directions_and_inversion_fire_once_after_threshold() {
        for scrolling in [false, true] {
            for invert in [false, true] {
                for up in [false, true] {
                    let (mut s, c, tx, mut rx) = setup_vertical(scrolling, invert);
                    let sign = if up { 1.0 } else { -1.0 };
                    for (i, travel) in [0.0, 0.01, 0.05, 0.1, 0.2, -0.2].into_iter().enumerate() {
                        s.frame(
                            &frame(3, 0.5, 0.5 + sign * travel),
                            3,
                            Duration::from_millis(i as u64 * 10),
                            &tx,
                            &c,
                        );
                        if i < 3 {
                            assert!(rx.try_recv().is_err());
                        }
                    }
                    let Event::Gesture(Lifecycle::Workspace { next, context, .. }) =
                        rx.try_recv().unwrap().1
                    else {
                        panic!("vertical workspace action");
                    };
                    assert_eq!(next, up != invert);
                    assert_eq!(context.space, SpaceId::new(10));
                    assert!(!context.action.scrolling);
                    assert!(rx.try_recv().is_err());
                    assert!(c.latest(1).is_none());
                }
            }
        }
    }

    #[test]
    fn vertical_workspace_respects_thresholds_below_intent_floor() {
        for scrolling in [false, true] {
            for threshold in [0.01, 0.02] {
                let mut config = Config::default();
                config.settings.gestures.enabled = true;
                config.settings.gestures.swipe_axis = SwipeAxis::Vertical;
                config.settings.gestures.distance_pct = threshold;
                config.settings.layout.scrolling.gestures.enabled = scrolling;
                let (mut s, c, tx, mut rx) = setup_config(config, scrolling, 3);
                for (i, travel) in [0.0, threshold / 2.0].into_iter().enumerate() {
                    s.frame(
                        &frame(3, 0.5, 0.5 + travel as f32),
                        3,
                        Duration::from_millis(i as u64 * 10),
                        &tx,
                        &c,
                    );
                    assert!(rx.try_recv().is_err());
                }
                s.frame(
                    &frame(3, 0.5, 0.5 + threshold as f32 + 0.001),
                    3,
                    Duration::from_millis(20),
                    &tx,
                    &c,
                );
                assert!(matches!(
                    rx.try_recv().expect("configured vertical threshold must commit").1,
                    Event::Gesture(Lifecycle::Workspace { next: true, .. })
                ));
                s.frame(&frame(3, 0.5, 0.8), 3, Duration::from_millis(30), &tx, &c);
                assert!(rx.try_recv().is_err());
                assert!(c.latest(1).is_none());
            }
        }
    }

    #[test]
    fn same_finger_count_routes_lock_before_cross_axis_movement() {
        for vertical in [false, true] {
            let (mut s, c, tx, mut rx) = setup_vertical(true, false);
            for (i, (along, across)) in
                [(0.0, 0.0), (0.04, 0.001), (0.05, 0.3), (0.1, 0.3)].into_iter().enumerate()
            {
                let (x, y) = if vertical {
                    (across, along)
                } else {
                    (along, across)
                };
                s.frame(
                    &frame(3, 0.5 + x, 0.5 + y),
                    3,
                    Duration::from_millis(i as u64 * 10),
                    &tx,
                    &c,
                );
            }
            let event = rx.try_recv().unwrap().1;
            if vertical {
                assert!(matches!(
                    event,
                    Event::Gesture(Lifecycle::Workspace { next: true, .. })
                ));
                assert!(c.latest(1).is_none());
            } else {
                assert!(matches!(event, Event::Gesture(Lifecycle::Begin { .. })));
                assert!((c.latest(1).unwrap().total_x - 0.24).abs() < 1e-6);
            }
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn horizontal_scroll_starts_promptly_with_a_vertical_workspace_binding() {
        let onsets = [-1., 1.].map(|direction| {
            let (mut s, c, tx, mut rx) = setup_vertical(true, false);
            let mut began = None;
            for i in 0..=16 {
                let time = Duration::from_millis(i * 8);
                let x = 0.5 + direction * i as f32 * 0.00275;
                let y = 0.5 + i as f32 * 0.00015;
                s.frame(&frame(3, x, y), 3, time, &tx, &c);
                if let Ok((_, event)) = rx.try_recv() {
                    assert!(matches!(event, Event::Gesture(Lifecycle::Begin { .. })));
                    assert!(began.replace(time).is_none());
                    assert_eq!(c.latest(1).unwrap().total_x, 0.);
                }
                if let Some(sample) = c.latest(1)
                    && sample.total_x != 0.
                {
                    assert_eq!(sample.total_x.signum(), f64::from(direction));
                    return (began.unwrap(), time);
                }
            }
            panic!("horizontal swipe produced no motion")
        });
        assert!(
            onsets.iter().all(|&(begin, motion)| {
                begin <= Duration::from_millis(32) && motion <= Duration::from_millis(40)
            }),
            "{onsets:?}"
        );
    }

    #[test]
    fn placement_wobble_can_turn_into_a_vertical_workspace_swipe() {
        let (mut s, c, tx, mut rx) = setup_vertical(true, false);
        for (i, (x, y)) in [
            (0., 0.),
            (0.005, 0.),
            (0.018, 0.015),
            (0.015, 0.04),
            (0.01, 0.2),
        ]
        .into_iter()
        .enumerate()
        {
            s.frame(
                &frame(3, 0.5 + x, 0.5 + y),
                3,
                Duration::from_millis(i as u64 * 8),
                &tx,
                &c,
            );
        }
        assert!(matches!(
            rx.try_recv().unwrap().1,
            Event::Gesture(Lifecycle::Workspace { next: true, .. })
        ));
        assert!(rx.try_recv().is_err());
        assert!(c.latest(1).is_none());
    }

    #[test]
    fn vertical_workspace_ignores_placement_noise_and_diagonal_ties() {
        let (mut s, c, tx, mut rx) = setup_vertical(true, false);
        for (i, (x, y)) in [(0.5, 0.5), (0.505, 0.501), (0.5625, 0.5625)].into_iter().enumerate() {
            let mut contacts = frame(3, x, y);
            for contact in &mut contacts {
                contact.normalized.position.x = x;
            }
            s.frame(&contacts, 3, Duration::from_millis(i as u64 * 10), &tx, &c);
            assert!(rx.try_recv().is_err());
            assert!(c.latest(1).is_none());
        }
        let mut contacts = frame(3, 0.6, 0.5625);
        for contact in &mut contacts {
            contact.normalized.position.x = 0.6;
        }
        s.frame(&contacts, 3, Duration::from_millis(30), &tx, &c);
        assert!(matches!(
            rx.try_recv().unwrap().1,
            Event::Gesture(Lifecycle::Begin { .. })
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn four_finger_vertical_gestures_and_later_three_fingers_stay_native() {
        let (mut s, c, tx, mut rx) = setup_vertical(true, false);
        for (i, (count, y)) in
            [(3, 0.5), (4, 0.5), (4, 0.7), (3, 0.8), (3, 0.2)].into_iter().enumerate()
        {
            s.frame(
                &frame(count, 0.5, y),
                count,
                Duration::from_millis(i as u64 * 10),
                &tx,
                &c,
            );
        }
        assert!(rx.try_recv().is_err());
        assert!(c.latest(1).is_none());
        assert_eq!(s.owner, Owner::System);
    }

    #[test]
    fn disabled_vertical_workspace_and_reset_do_not_rearm_as_horizontal_scrolls() {
        for reset in [false, true] {
            let mut config = Config::default();
            config.settings.gestures.swipe_axis = SwipeAxis::Vertical;
            config.settings.gestures.enabled = reset;
            config.settings.layout.scrolling.gestures.enabled = true;
            let (mut s, c, tx, mut rx) = setup_config(config, true, 3);
            s.frame(&frame(3, 0.5, 0.5), 3, Duration::ZERO, &tx, &c);
            if reset {
                c.reset(&tx);
                assert!(matches!(
                    rx.try_recv().unwrap().1,
                    Event::Gesture(Lifecycle::Reset)
                ));
            }
            s.frame(&frame(3, 0.5, 0.6), 3, Duration::from_millis(10), &tx, &c);
            s.frame(&frame(3, 0.8, 0.6), 3, Duration::from_millis(20), &tx, &c);
            assert!(rx.try_recv().is_err());
            assert!(c.latest(1).is_none());
        }
    }

    #[test]
    fn vertical_workspace_partial_lift_cannot_commit_without_full_lift() {
        let (mut s, c, tx, mut rx) = setup_vertical(true, false);
        for (i, (count, y)) in
            [(3, 0.5), (3, 0.54), (2, 0.55), (3, 0.7), (0, 0.7)].into_iter().enumerate()
        {
            s.frame(
                &frame(count, 0.5, y),
                count,
                Duration::from_millis(i as u64 * 10),
                &tx,
                &c,
            );
        }
        assert!(rx.try_recv().is_err());
        assert!(c.latest(1).is_none());
    }

    #[test]
    fn continuous_motion_commits_once_and_topology_requires_full_lift() {
        let (mut s, c, tx, mut rx) = setup(true);
        s.frame(&frame(2, 0.4, 0.4), 2, Duration::ZERO, &tx, &c);
        assert!(rx.try_recv().is_err());
        s.frame(&frame(3, 0.4, 0.4), 3, Duration::ZERO, &tx, &c);
        s.frame(&frame(3, 0.39, 0.401), 3, Duration::from_millis(10), &tx, &c);
        assert!(matches!(
            rx.try_recv().unwrap().1,
            Event::Gesture(Lifecycle::Begin { .. })
        ));
        s.frame(&frame(3, 0.37, 0.6), 3, Duration::from_millis(20), &tx, &c);
        assert_eq!(s.owner, Owner::Wm); // committed direction ignores later wobble
        assert!((c.latest(1).unwrap().total_x + 0.08).abs() < 1e-6);
        assert!(rx.try_recv().is_err()); // no per-frame actor traffic
        s.frame(&frame(4, 0.37, 0.6), 4, Duration::from_millis(30), &tx, &c);
        assert!(matches!(
            rx.try_recv().unwrap().1,
            Event::Gesture(Lifecycle::End { cancelled: true, .. })
        ));
        s.frame(&frame(3, 0.2, 0.4), 3, Duration::from_millis(40), &tx, &c);
        assert!(rx.try_recv().is_err());
        s.frame(&[], 0, Duration::from_millis(50), &tx, &c);
        assert!(rx.try_recv().is_err());
    }
    #[test]
    fn workspace_threshold_and_inversion_fire_only_once() {
        for invert in [false, true] {
            let (mut s, c, tx, mut rx) = setup_settings(false, 3, invert);
            for (i, x) in [0.5, 0.49, 0.45, 0.4, 0.3].into_iter().enumerate() {
                s.frame(
                    &frame(3, x, 0.5),
                    3,
                    Duration::from_millis(i as u64 * 10),
                    &tx,
                    &c,
                );
                if i < 3 {
                    assert!(rx.try_recv().is_err());
                }
            }
            let Event::Gesture(Lifecycle::Workspace { next, context, .. }) =
                rx.try_recv().unwrap().1
            else {
                panic!("workspace action");
            };
            assert_eq!(next, !invert);
            assert_eq!(context.space, SpaceId::new(10));
            assert!(rx.try_recv().is_err());
            assert!(c.latest(1).is_none());
        }
    }
    #[test]
    fn vertical_release_and_config_reset_do_not_rearm() {
        for reset in [false, true] {
            let (mut s, c, tx, mut rx) = setup(true);
            s.frame(&frame(3, 0.5, 0.5), 3, Duration::ZERO, &tx, &c);
            if reset {
                c.reset(&tx);
                rx.try_recv().unwrap();
            }
            s.frame(
                &frame(3, if reset { 0.6 } else { 0.501 }, if reset { 0.5 } else { 0.6 }),
                3,
                Duration::from_millis(10),
                &tx,
                &c,
            );
            s.frame(&frame(3, 0.3, 0.6), 3, Duration::from_millis(20), &tx, &c);
            assert_eq!(s.owner, Owner::System);
            assert!(rx.try_recv().is_err());
            s.frame(&[], 0, Duration::from_millis(30), &tx, &c);
        }
    }

    #[test]
    fn slow_horizontal_swipe_tolerates_initial_finger_placement_noise() {
        for scrolling in [false, true] {
            let (mut s, c, tx, mut rx) = setup(scrolling);
            s.frame(&frame(3, 0.4, 0.4), 3, Duration::ZERO, &tx, &c);
            s.frame(&frame(3, 0.401, 0.405), 3, Duration::from_millis(100), &tx, &c);
            assert_eq!(
                s.owner,
                Owner::Undecided,
                "placement noise must not reject the stroke"
            );
            s.frame(&frame(3, 0.41, 0.405), 3, Duration::from_millis(500), &tx, &c);
            s.frame(&frame(3, 0.5, 0.405), 3, Duration::from_secs(5), &tx, &c);
            assert_eq!(s.owner, Owner::Wm);
            let event = rx.try_recv().unwrap().1;
            assert!(
                matches!(event, Event::Gesture(Lifecycle::Begin { .. })) && scrolling
                    || matches!(event, Event::Gesture(Lifecycle::Workspace { .. })) && !scrolling
            );
            assert!(rx.try_recv().is_err());
        }
    }
    #[test]
    fn stationary_wobble_is_filtered_without_losing_slow_accumulated_motion() {
        let (mut s, c, tx, mut rx) = setup(true);
        s.frame(&frame(3, 0.5, 0.5), 3, Duration::ZERO, &tx, &c);
        s.frame(&frame(3, 0.55, 0.5), 3, Duration::from_millis(10), &tx, &c);
        assert!(matches!(
            rx.try_recv().unwrap().1,
            Event::Gesture(Lifecycle::Begin { .. })
        ));
        let held = c.latest(1).unwrap().total_x;
        assert_eq!(held, 0.0, "intent-recognition travel must be invisible");
        for (time, x) in [(20, 0.55005), (30, 0.54995), (40, 0.5501), (50, 0.5502)] {
            s.frame(&frame(3, x, 0.5), 3, Duration::from_millis(time), &tx, &c);
            let sample = c.latest(1).unwrap();
            assert_eq!(
                sample.total_x, held,
                "stationary fingers must not move the camera"
            );
            assert_eq!(sample.timestamp, Duration::from_millis(time));
        }
        s.frame(&frame(3, 0.5504, 0.5), 3, Duration::from_secs(1), &tx, &c);
        assert!((c.latest(1).unwrap().total_x - held - 0.0016).abs() < 1e-6);
        assert!(s.active);
        assert!(rx.try_recv().is_err());
        s.frame(&[], 0, Duration::from_millis(1010), &tx, &c);
        assert!(matches!(
            rx.try_recv().unwrap().1,
            Event::Gesture(Lifecycle::End { cancelled: false, .. })
        ));
    }
    #[test]
    fn dock_delivery_prevents_a_late_physical_claim() {
        for native_owner in [Owner::System, Owner::Wm] {
            let (mut s, c, tx, mut rx) = setup(true);
            c.ownership_guard().dock_owner = Some(native_owner);
            s.frame(&frame(3, 0.5, 0.5), 3, Duration::ZERO, &tx, &c);
            s.frame(&frame(3, 0.6, 0.5), 3, Duration::from_secs(1), &tx, &c);
            if native_owner == Owner::System {
                assert!(
                    rx.try_recv().is_err(),
                    "Dock and Wm must not both handle a stroke"
                );
            } else {
                assert!(
                    matches!(rx.try_recv().unwrap().1, Event::Gesture(Lifecycle::Begin { .. })),
                    "reserving native delivery must still allow slow physical recognition"
                );
            }
        }
    }
    #[test]
    fn sequential_finger_lift_keeps_normal_release() {
        let (mut s, c, tx, mut rx) = setup(true);
        for (time, count, x) in [
            (0, 3, 0.5),
            (10, 3, 0.51),
            (20, 3, 0.55),
            (25, 2, 0.55),
            (30, 0, 0.55),
        ] {
            s.frame(
                &frame(count, x, 0.5),
                count,
                Duration::from_millis(time),
                &tx,
                &c,
            );
        }
        assert!(matches!(
            rx.try_recv().unwrap().1,
            Event::Gesture(Lifecycle::Begin { .. })
        ));
        let Event::Gesture(Lifecycle::End { sample, cancelled }) = rx.try_recv().unwrap().1 else {
            panic!("release");
        };
        assert!(
            !cancelled,
            "lifting fingers one at a time is an ordinary release"
        );
        assert_eq!(sample.timestamp, Duration::from_millis(20));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn scrolling_and_workspace_swipes_can_use_distinct_finger_counts() {
        let (mut s, c, tx, mut rx) = setup_settings(true, 4, false);
        for (time, count, x) in [(0, 1, 0.5), (5, 3, 0.5), (10, 4, 0.5), (20, 4, 0.4)] {
            s.frame(
                &frame(count, x, 0.5),
                count,
                Duration::from_millis(time),
                &tx,
                &c,
            );
        }
        let Event::Gesture(Lifecycle::Workspace { next, .. }) =
            rx.try_recv().expect("four-finger workspace swipe").1
        else {
            panic!("workspace action");
        };
        assert!(next);
        assert!(rx.try_recv().is_err());
    }
    #[test]
    fn partial_lift_that_stays_down_cancels_and_never_rearms() {
        let (mut s, c, tx, mut rx) = setup(true);
        s.frame(&frame(3, 0.5, 0.5), 3, Duration::ZERO, &tx, &c);
        s.frame(&frame(3, 0.55, 0.5), 3, Duration::from_millis(10), &tx, &c);
        rx.try_recv().unwrap();
        s.frame(&frame(2, 0.55, 0.5), 2, Duration::from_millis(20), &tx, &c);
        assert!(rx.try_recv().is_err());
        s.frame(&frame(2, 0.55, 0.5), 2, Duration::from_millis(75), &tx, &c);
        assert!(matches!(
            rx.try_recv().unwrap().1,
            Event::Gesture(Lifecycle::End { cancelled: true, .. })
        ));
        s.frame(&frame(3, 0.7, 0.5), 3, Duration::from_millis(80), &tx, &c);
        assert!(rx.try_recv().is_err());
        s.frame(&[], 0, Duration::from_millis(90), &tx, &c);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn control_ring_buffer_drains_all_intermediate_samples_in_order() {
        let (_, c, _, _) = setup(true);
        for i in 1..=10 {
            c.publish(Motion {
                session: 1,
                total_x: i as f64 * 0.01,
                timestamp: Duration::from_millis(i * 8),
            });
        }
        let mut out = Vec::new();
        c.drain_since(1, Duration::from_millis(24), &mut out);
        assert_eq!(out.len(), 7);
        assert_eq!(out[0].timestamp, Duration::from_millis(32));
        assert_eq!(out[6].timestamp, Duration::from_millis(80));
        assert!((out[6].total_x - 0.10).abs() < 1e-9);
        assert_eq!(c.latest(1).unwrap().timestamp, Duration::from_millis(80));

        c.drain_since(2, Duration::ZERO, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn moving_hysteresis_passes_unquantized_steps_and_reenters_stationary_after_hold() {
        let (mut s, c, tx, mut rx) = setup(true);
        s.frame(&frame(3, 0.5, 0.5), 3, Duration::ZERO, &tx, &c);
        s.frame(&frame(3, 0.55, 0.5), 3, Duration::from_millis(10), &tx, &c);
        assert!(matches!(
            rx.try_recv().unwrap().1,
            Event::Gesture(Lifecycle::Begin { .. })
        ));
        s.frame(&frame(3, 0.5504, 0.5), 3, Duration::from_millis(20), &tx, &c);
        let first = c.latest(1).unwrap().total_x;
        assert!((first - 0.0016).abs() < 1e-6);
        s.frame(&frame(3, 0.5505, 0.5), 3, Duration::from_millis(28), &tx, &c);
        let second = c.latest(1).unwrap().total_x;
        assert!(second > first);
        s.frame(&frame(3, 0.5505, 0.5), 3, Duration::from_millis(36), &tx, &c);
        s.frame(&frame(3, 0.5505, 0.5), 3, Duration::from_millis(76), &tx, &c);
        let held = c.latest(1).unwrap().total_x;
        s.frame(&frame(3, 0.5506, 0.5), 3, Duration::from_millis(84), &tx, &c);
        assert_eq!(c.latest(1).unwrap().total_x, held);
    }
}
