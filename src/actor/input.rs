// Modified by kdnk for wm on 2026-11-14. Original attribution is preserved in LICENSE.
//! Keyboard, mouse and native gesture arbitration on one HID input thread.

use std::cell::{Cell, RefCell};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use objc2_app_kit::{NSEvent, NSEventType};
use objc2_core_foundation::{CGPoint, CGRect};
#[cfg(not(test))]
use objc2_core_graphics::CGEventTapOptions as CGTapOpt;
use objc2_core_graphics::{
    CGDisplayBounds, CGEvent, CGEventField, CGEventFlags, CGEventMask, CGEventSource,
    CGEventSourceStateID, CGEventTapLocation as CGTapLoc, CGEventTapProxy, CGEventType,
};
use tracing::{debug, error, warn};

mod bindings;
use bindings::BindingModes;

use super::reactor::{self, Event};
use crate::actor;
use crate::actor::spaces::ForwardedSpaceState;
use crate::actor::wm_controller::{self, WmCommand, WmEvent};
use crate::common::collections::{HashMap, HashSet};
use crate::common::config::{
    BindingModeSpecs, Config, DragDropSettings, HorizontalMouseWarp, MouseAction, MouseModifier,
};
use crate::sys::event::{self, Hotkey, KeyCode};
use crate::sys::geometry::CGRectExt;
use crate::sys::hotkey::{
    Modifiers, is_modifier_key, key_code_from_event, modifier_key_is_active, modifiers_from_flags,
    modifiers_from_flags_with_keys,
};
use crate::sys::screen::{CoordinateConverter, SpaceId};
use crate::sys::timer::Timer;
use crate::sys::{gesture, power, window_server};

const MOUSE_MOVE_MIN_INTERVAL_NS_NORMAL: u64 = 16_000_000; // 16ms ~= 62 Hz
const MOUSE_MOVE_MIN_INTERVAL_NS_LOW_POWER: u64 = 32_000_000; // 32ms ~= 31 Hz

#[derive(Debug)]
pub enum Request {
    Warp(CGPoint),
    FocusPointer(FocusPointer),
    /// Carry the cursor's position within `from` to the same spot in `to`.
    WarpRelative {
        from: Option<CGRect>,
        to: CGRect,
    },
    HideOnFocus,
    EnforceHidden,
    SpaceStateUpdated(ForwardedSpaceState, CoordinateConverter),
    SetEventProcessing(bool),
    SetFocusFollowsMouseEnabled(bool),
    EnableHotkeys,
    SetBindingMode(String),
    KeyboardLayoutChanged,
    ConfigUpdated(Config),
    /// Complete gesture routes for visible spaces with Wm management enabled.
    ScrollingAvailabilityChanged(Vec<(SpaceId, bool)>),
    SetLowPowerMode(bool),
    SetMissionControlActive(bool, Vec<CGRect>),
    ReleaseMissionControl,
}

#[derive(Clone, Copy, Debug)]
pub struct FocusPointer {
    pub window: Option<window_server::WindowServerId>,
    pub visible: CGRect,
    pub retain: CGRect,
}

impl FocusPointer {
    pub(crate) fn for_window(
        window: Option<window_server::WindowServerId>,
        current: CGRect,
        destination: CGRect,
        usable: CGRect,
    ) -> Option<Self> {
        let visible = destination.intersection(&usable);
        (visible.size.width > 0.0 && visible.size.height > 0.0).then_some(Self {
            window,
            visible,
            retain: current.intersection(&visible),
        })
    }

    fn warp_point(
        self,
        cursor: Option<CGPoint>,
        under_cursor: Option<window_server::WindowServerId>,
    ) -> Option<CGPoint> {
        let retain = self.window.is_some()
            && under_cursor == self.window
            && self.retain.size.width > 0.0
            && self.retain.size.height > 0.0
            && cursor.is_some_and(|point| self.retain.contains(point));
        (!retain).then(|| self.visible.mid())
    }
}

#[derive(Clone, Copy)]
struct OverviewHotkey {
    trigger: Option<KeyCode>,
    flags: CGEventFlags,
}

#[derive(Clone, Copy)]
struct DeferredHover {
    timestamp: u64,
    deadline: Instant,
}

pub struct Input {
    events_tx: reactor::Sender,
    requests_rx: Option<Receiver>,
    state: RefCell<State>,
    event_mask: Cell<CGEventMask>,
    mission_control_active: Cell<bool>,
    activate_on_hotkey_release: Cell<bool>,
    overview_hotkey: Cell<Option<OverviewHotkey>>,
    mission_control_bounds: RefCell<Vec<CGRect>>,
    overview_buttons: Cell<u8>,
    mouse_move_last_timestamp: Cell<Option<u64>>,
    mouse_move_min_interval_ticks: Cell<u64>,
    deferred_hover: Cell<Option<DeferredHover>>,
    mouse_location: Cell<CGPoint>,
    horizontal_mouse_warp: Cell<Option<HorizontalMouseWarp>>,
    warp_screens: RefCell<Vec<CGRect>>,
    mouse_focus_publisher: reactor::MouseFocusPublisher,
    native_motion_active: Arc<AtomicBool>,
    gesture_control: super::gesture::Control,
    gesture_filter: RefCell<gesture::Filter>,
    tap: RefCell<Option<crate::sys::event_tap::EventTap>>,
    #[cfg(not(test))]
    tap_generation: Cell<u64>,
    disable_hotkey: RefCell<Option<Hotkey>>,
    bindings: RefCell<BindingModes>,
    wm_sender: wm_controller::Sender,
    mission_control_tx: RefCell<Option<super::mission_control::Sender>>,
}

impl Drop for Input {
    fn drop(&mut self) {
        // Unregister callbacks before their state is destroyed.
        self.gesture_control.stop(&self.events_tx);
        self.tap.get_mut().take();
    }
}

struct State {
    hide_count: u32,
    mouse_hides_on_focus: bool,
    mouse_follows_focus: bool,
    focus_follows_mouse_config_enabled: bool,
    converter: CoordinateConverter,
    screens: Vec<CGRect>,
    event_processing_enabled: bool,
    focus_follows_mouse_enabled: bool,
    disable_hotkey_active: bool,
    low_power_mode: bool,
    pressed_keys: HashSet<KeyCode>,
    current_flags: CGEventFlags,
    screen_spaces: Vec<(CGRect, SpaceId)>,
    scrolling_by_space: HashMap<SpaceId, bool>,
    mouse_features_enabled: bool,
    mouse_settings: DragDropSettings,
    captured_button: Option<crate::actor::drag::MouseButton>,
    native_press_screen: Option<CGRect>,
    drag_motion_publisher: Option<crate::actor::drag::DragMotionPublisher>,
    gesture_settings: super::gesture::Settings,
}

impl Default for State {
    fn default() -> Self {
        Self {
            hide_count: 0,
            mouse_hides_on_focus: false,
            mouse_follows_focus: false,
            focus_follows_mouse_config_enabled: false,
            converter: CoordinateConverter::default(),
            screens: Vec::new(),
            event_processing_enabled: false,
            focus_follows_mouse_enabled: true,
            disable_hotkey_active: false,
            low_power_mode: power::is_low_power_mode_enabled(),
            pressed_keys: HashSet::with_capacity_and_hasher(256, Default::default()),
            current_flags: CGEventFlags::empty(),
            screen_spaces: Vec::new(),
            scrolling_by_space: HashMap::default(),
            mouse_features_enabled: false,
            mouse_settings: DragDropSettings::default(),
            captured_button: None,
            native_press_screen: None,
            drag_motion_publisher: None,
            gesture_settings: super::gesture::Settings::new(&Config::default()),
        }
    }
}

pub type Sender = actor::Sender<Request>;
pub type Receiver = actor::Receiver<Request>;

struct CallbackCtx {
    // Input owns the tap; the callback cannot outlive it or leave its thread.
    this: *const Input,
    recovery_tx: tokio::sync::mpsc::UnboundedSender<Recovery>,
    #[cfg(not(test))]
    tap_generation: u64,
}

#[derive(Clone, Copy, Debug)]
enum Recovery {
    #[cfg(not(test))]
    TapInvalidated(u64),
    NativeGestureHeld,
    HoverDeferred,
}

#[cfg(not(test))]
unsafe fn drop_input_ctx(ptr: *mut std::ffi::c_void) {
    unsafe { drop(Box::from_raw(ptr as *mut CallbackCtx)) };
}

impl Input {
    fn desired_event_mask(&self) -> CGEventMask {
        let state = self.state.borrow();
        let disable_hotkey = self.disable_hotkey.borrow();
        let keyed_disable =
            disable_hotkey.as_ref().is_some_and(|key| !is_modifier_key(key.key_code));
        let hotkeys_enabled = self.bindings.borrow().has_hotkeys();
        let track_focus_input = state.event_processing_enabled && state.mouse_follows_focus;
        let mut mask = build_event_mask(
            // Keyboard launchers must end wake/unlock activation suppression
            // even when no Wm keyboard bindings are configured.
            true,
            hotkeys_enabled || disable_hotkey.is_some() || track_focus_input,
            (state.event_processing_enabled
                && (state.mouse_hides_on_focus
                    || self.horizontal_mouse_warp.get().is_some()
                    || (state.focus_follows_mouse_config_enabled
                        && state.focus_follows_mouse_enabled)))
                || self.mission_control_active.get(),
            state.event_processing_enabled
                && (state.mouse_hides_on_focus || state.mouse_follows_focus),
            // Mouse-up delivery is part of the stable configured mask. Drag
            // start/stop is frequent enough that rebuilding the WindowServer
            // tap costs more than filtering these releases in the callback.
            state.event_processing_enabled,
            keyed_disable || (self.activate_on_hotkey_release.get() && hotkeys_enabled),
        );
        if self.mission_control_active.get() {
            mask |= (1u64 << CGEventType::LeftMouseDown.0)
                | (1u64 << CGEventType::LeftMouseUp.0)
                | (1u64 << CGEventType::LeftMouseDragged.0)
                | (1u64 << CGEventType::RightMouseDown.0)
                | (1u64 << CGEventType::RightMouseDragged.0)
                | (1u64 << CGEventType::RightMouseUp.0)
                | (1u64 << CGEventType::ScrollWheel.0);
        }
        if state.event_processing_enabled && state.mouse_features_enabled {
            mask |=
                (1u64 << CGEventType::LeftMouseDown.0) | (1u64 << CGEventType::LeftMouseDragged.0);
            if state.mouse_settings.action2 != MouseAction::None {
                mask |= (1u64 << CGEventType::RightMouseDown.0)
                    | (1u64 << CGEventType::RightMouseDragged.0);
            }
        }
        if state.event_processing_enabled && self.horizontal_mouse_warp.get().is_some() {
            mask |= (1u64 << CGEventType::LeftMouseDragged.0)
                | (1u64 << CGEventType::RightMouseDragged.0);
        }
        if state.gesture_settings.enabled() || self.mission_control_active.get() {
            mask |= gesture::EVENT_MASK;
        }
        mask
    }

    #[cfg(test)]
    fn create_tap_with_mask(
        &self,
        _mask: CGEventMask,
        _recovery_tx: tokio::sync::mpsc::UnboundedSender<Recovery>,
    ) -> Option<crate::sys::event_tap::EventTap> {
        None
    }

    #[cfg(not(test))]
    fn create_tap_with_mask(
        &self,
        mask: CGEventMask,
        recovery_tx: tokio::sync::mpsc::UnboundedSender<Recovery>,
    ) -> Option<crate::sys::event_tap::EventTap> {
        let tap_generation = self.tap_generation.get().wrapping_add(1);
        let ctx = Box::new(CallbackCtx {
            this: self as *const Input,
            recovery_tx,
            tap_generation,
        });
        let ctx_ptr = Box::into_raw(ctx) as *mut std::ffi::c_void;

        let tap = unsafe {
            crate::sys::event_tap::EventTap::new(
                CGTapLoc::HIDEventTap,
                CGTapOpt::Default,
                mask,
                Some(input_callback),
                ctx_ptr,
                Some(drop_input_ctx),
                Some(event_tap_reenabled),
                Some(event_tap_invalidated),
            )
        };

        if tap.is_none() {
            unsafe { drop(Box::from_raw(ctx_ptr as *mut CallbackCtx)) };
        }

        if tap.is_some() {
            self.tap_generation.set(tap_generation);
        }
        tap
    }

    fn rebuild_event_tap_mask_if_needed(
        &self,
        recovery_tx: &tokio::sync::mpsc::UnboundedSender<Recovery>,
    ) {
        let next_mask = self.desired_event_mask();
        if next_mask == self.event_mask.get() && (next_mask == 0 || self.tap.borrow().is_some()) {
            return;
        }

        if self.tap.borrow().is_some() {
            self.deferred_hover.take();
        }
        self.reset_gestures();
        self.tap.borrow_mut().take();
        if next_mask == 0 {
            self.event_mask.set(0);
            return;
        }
        let Some(new_tap) = self.create_tap_with_mask(next_mask, recovery_tx.clone()) else {
            warn!("Failed to rebuild event tap with updated mask");
            return;
        };

        *self.tap.borrow_mut() = Some(new_tap);
        self.event_mask.set(next_mask);
    }

    #[cfg(not(test))]
    fn rebuild_invalidated_event_tap(
        &self,
        generation: u64,
        recovery_tx: &tokio::sync::mpsc::UnboundedSender<Recovery>,
    ) {
        if generation != self.tap_generation.get() {
            debug!(generation, "Ignoring invalidation from a replaced event tap");
            return;
        }

        self.tap.borrow_mut().take();
        self.reconcile_after_tap_reenabled();
        self.rebuild_event_tap_mask_if_needed(recovery_tx);
    }

    pub fn new(
        config: Config,
        events_tx: reactor::Sender,
        requests_rx: Receiver,
        wm_sender: wm_controller::Sender,
        mission_control_tx: Option<super::mission_control::Sender>,
        native_motion_active: Arc<AtomicBool>,
    ) -> Self {
        let disable_hotkey = config
            .settings
            .focus_follows_mouse_disable_hotkey
            .clone()
            .and_then(|spec| spec.to_hotkey());
        let mut state = State::default();
        state.mouse_hides_on_focus = config.settings.mouse_hides_on_focus;
        state.mouse_follows_focus = config.settings.mouse_follows_focus;
        state.focus_follows_mouse_config_enabled = config.settings.focus_follows_mouse;
        state.mouse_features_enabled = config.settings.drag_drop.enabled;
        state.mouse_settings = config.settings.drag_drop;
        state.disable_hotkey_active = disable_hotkey
            .as_ref()
            .map(|target| state.compute_disable_hotkey_active(target))
            .unwrap_or(false);
        state.gesture_settings = super::gesture::Settings::new(&config);
        let gesture_control = super::gesture::Control::new(&config);
        let mouse_move_min_interval_ticks = mouse_move_sampling_profile(state.low_power_mode);
        let input = Input {
            events_tx,
            requests_rx: Some(requests_rx),
            state: RefCell::new(state),
            event_mask: Cell::new(0),
            mission_control_active: Cell::new(false),
            activate_on_hotkey_release: Cell::new(
                config.settings.ui.mission_control.activate_on_hotkey_release,
            ),
            overview_hotkey: Cell::new(None),
            mission_control_bounds: RefCell::new(Vec::new()),
            overview_buttons: Cell::new(0),
            mouse_move_last_timestamp: Cell::new(None),
            mouse_move_min_interval_ticks: Cell::new(mouse_move_min_interval_ticks),
            deferred_hover: Cell::new(None),
            mouse_location: Cell::new(CGPoint::new(0.0, 0.0)),
            horizontal_mouse_warp: Cell::new(config.settings.horizontal_mouse_warp),
            warp_screens: RefCell::new(Vec::new()),
            mouse_focus_publisher: reactor::MouseFocusPublisher::default(),
            native_motion_active,
            gesture_control,
            gesture_filter: RefCell::new(gesture::Filter::default()),
            tap: RefCell::new(None),
            #[cfg(not(test))]
            tap_generation: Cell::new(0),
            disable_hotkey: RefCell::new(disable_hotkey),
            bindings: RefCell::default(),
            wm_sender,
            mission_control_tx: RefCell::new(mission_control_tx),
        };
        input.update_binding_specs(config.binding_mode_specs);
        input
    }

    pub async fn run(mut self) {
        let mut requests_rx = self.requests_rx.take().unwrap();
        let (recovery_tx, mut recovery_rx) = tokio::sync::mpsc::unbounded_channel();

        let this = Box::new(self);

        this.rebuild_event_tap_mask_if_needed(&recovery_tx);
        let _gesture_monitor = this.gesture_control.start(this.events_tx.clone());

        if this.state.borrow().mouse_hides_on_focus {
            if let Err(e) = window_server::allow_hide_mouse() {
                error!(
                    "Could not enable mouse hiding: {e:?}. \
                    mouse_hides_on_focus will have no effect."
                );
            }
        }

        // One reusable hold timer, rearmed only when the deadline changes.
        let mut hold_timer = Timer::manual();
        let mut armed = None;
        let mut hover_timer = Timer::manual();
        let mut hover_armed = None;
        loop {
            let hold_deadline = this.gesture_filter.borrow().hold_deadline();
            if hold_deadline != armed {
                armed = hold_deadline;
                hold_timer.set_next_fire(hold_deadline.map_or(Duration::MAX, |d| {
                    d.saturating_duration_since(std::time::Instant::now())
                }));
            }
            let hover_deadline = this.deferred_hover.get().map(|sample| sample.deadline);
            if hover_deadline != hover_armed {
                hover_armed = hover_deadline;
                hover_timer.set_next_fire(hover_deadline.map_or(Duration::MAX, |deadline| {
                    deadline.saturating_duration_since(Instant::now())
                }));
            }
            tokio::select! {
                Some(()) = hover_timer.next(), if hover_armed.is_some() => {
                    hover_armed = None;
                    if this.deferred_hover.get().is_some_and(|sample| sample.deadline <= Instant::now()) {
                        this.flush_deferred_hover();
                    }
                }
                Some(()) = hold_timer.next(), if armed.is_some() => {
                    // Fires once per arm; rearm next turn even if the deadline is unchanged.
                    armed = None;
                    let owner = this.gesture_control.ownership_guard();
                    this.gesture_filter.borrow_mut().release_expired(*owner);
                }

                // select evaluates disabled futures too; defer timer creation
                // so healthy taps allocate no timer and schedule no wakeup.
                _ = async { Timer::sleep(Duration::from_secs(1)).with_tolerance(Duration::from_millis(100)).await },
                    if this.tap.borrow().is_none() && this.desired_event_mask() != 0 => {
                    this.rebuild_event_tap_mask_if_needed(&recovery_tx);
                    if this.tap.borrow().is_some() { this.reconcile_after_tap_reenabled(); }
                }
                maybe_recovery = recovery_rx.recv() => {
                    let Some(recovery) = maybe_recovery else { break };
                    match recovery {
                        Recovery::NativeGestureHeld | Recovery::HoverDeferred => {}
                        #[cfg(not(test))]
                        Recovery::TapInvalidated(generation) => {
                            this.rebuild_invalidated_event_tap(generation, &recovery_tx);
                        }
                    }
                }
                maybe_request = requests_rx.recv() => {
                    let Some((span, request)) = maybe_request else { break };
                    let _guard = span.enter();
                    this.on_request(request, &recovery_tx);
                }
            }
        }
    }

    fn on_request(
        &self,
        request: Request,
        recovery_tx: &tokio::sync::mpsc::UnboundedSender<Recovery>,
    ) {
        if matches!(
            &request,
            Request::Warp(_)
                | Request::WarpRelative { .. }
                | Request::FocusPointer(_)
                | Request::SetEventProcessing(_)
                | Request::SetFocusFollowsMouseEnabled(_)
                | Request::ConfigUpdated(_)
                | Request::SetLowPowerMode(_)
                | Request::SetMissionControlActive(..)
                | Request::ReleaseMissionControl
                | Request::SpaceStateUpdated(..)
        ) {
            self.deferred_hover.take();
        }
        let reset_gestures = match &request {
            Request::SpaceStateUpdated(snapshot, _) => !snapshot
                .screens
                .iter()
                .filter_map(|s| s.space.map(|space| (s.frame, space)))
                .eq(self.state.borrow().screen_spaces.iter().copied()),
            Request::ScrollingAvailabilityChanged(modes) => {
                let state = self.state.borrow();
                modes.len() != state.scrolling_by_space.len()
                    || modes
                        .iter()
                        .any(|(space, mode)| state.scrolling_by_space.get(space) != Some(mode))
            }
            Request::SetEventProcessing(enabled) => {
                *enabled != self.state.borrow().event_processing_enabled
            }
            Request::SetMissionControlActive(active, _) => {
                *active != self.mission_control_active.get()
            }
            Request::ConfigUpdated(_) | Request::ReleaseMissionControl => true,
            _ => false,
        };
        if reset_gestures {
            self.reset_gestures();
        }
        let configure_gestures =
            reset_gestures || matches!(&request, Request::SpaceStateUpdated(..));
        let mut should_rebuild_mask = false;
        let mut state = self.state.borrow_mut();
        match request {
            Request::ReleaseMissionControl => {
                self.overview_hotkey.set(None);
                self.mission_control_tx.borrow_mut().take();
                self.mission_control_active.set(false);
                self.mission_control_bounds.borrow_mut().clear();
                self.overview_buttons.set(0);
                should_rebuild_mask = true;
            }
            Request::SetMissionControlActive(active, bounds) => {
                if *self.mission_control_bounds.borrow() != bounds {
                    self.overview_buttons.set(0);
                }
                *self.mission_control_bounds.borrow_mut() = bounds;
                if !active {
                    self.overview_buttons.set(0);
                }
                if !self.mission_control_active.replace(active) && active {
                    self.cancel_captured_drag(&mut state);
                }
                if active {
                    // Key releases can precede this asynchronous open acknowledgement.
                    self.finish_overview_hotkey();
                } else {
                    self.overview_hotkey.set(None);
                }
                self.reset_mouse_move_sample_gate();
                if active && state.hide_count > 0 {
                    state.show_mouse();
                }
                should_rebuild_mask = true;
            }
            Request::Warp(_)
            | Request::WarpRelative { .. }
            | Request::FocusPointer(_)
            | Request::HideOnFocus
            | Request::EnforceHidden
                if event::get_mouse_state() == Some(event::MouseState::Down) =>
            {
                state.show_mouse();
            }
            Request::Warp(_) | Request::WarpRelative { .. } | Request::FocusPointer(_) => {
                let point = match request {
                    Request::WarpRelative { from, to } => {
                        Some(relative_point(event::current_cursor_location().ok(), from, to))
                    }
                    Request::Warp(point) => Some(point),
                    Request::FocusPointer(focus) => {
                        let cursor = event::current_cursor_location().ok();
                        let under_cursor = cursor
                            .filter(|point| {
                                focus.window.is_some()
                                    && focus.retain.area() > 0.0
                                    && focus.retain.contains(*point)
                            })
                            .and_then(window_server::get_window_at_point);
                        focus.warp_point(cursor, under_cursor)
                    }
                    _ => unreachable!(),
                };
                self.mouse_focus_publisher.discard_through(event::hid_event_timestamp_now());
                if let Some(point) = point {
                    #[cfg(not(test))]
                    let result = event::warp_mouse(point);
                    #[cfg(test)]
                    let result: Result<(), objc2_core_graphics::CGError> = Ok(());
                    match result {
                        Ok(()) => self.mouse_location.set(point),
                        Err(error) => warn!("Failed to warp mouse: {error:?}"),
                    }
                }
                self.mouse_focus_publisher.discard_through(event::hid_event_timestamp_now());
                if state.mouse_hides_on_focus && state.hide_count == 0 {
                    debug!("Hiding mouse");
                    state.hide_mouse();
                }
            }
            Request::HideOnFocus => {
                if state.mouse_hides_on_focus && state.hide_count == 0 {
                    debug!("Hiding mouse after window focus changed");
                    state.hide_mouse();
                }
            }
            Request::EnforceHidden => {
                if state.hide_count > 0 {
                    state.hide_mouse();
                }
            }
            Request::SpaceStateUpdated(space_state, converter) => {
                state.screens = space_state.screens.iter().map(|screen| screen.frame).collect();
                // ScreenInfo.frame excludes menu bar/Dock areas; cursor edges use raw CG bounds.
                let mut screens = self.warp_screens.borrow_mut();
                *screens = space_state
                    .screens
                    .iter()
                    .map(|screen| CGDisplayBounds(screen.id.as_u32()))
                    .collect();
                sort_warp_screens(&mut screens, self.horizontal_mouse_warp.get());
                state.screen_spaces = space_state
                    .screens
                    .into_iter()
                    .filter_map(|screen| screen.space.map(|space| (screen.frame, space)))
                    .collect();
                state.converter = converter;
            }
            Request::SetEventProcessing(enabled) => {
                self.cancel_captured_drag(&mut state);
                state.event_processing_enabled = enabled;
                if enabled {
                    self.reset_mouse_move_sample_gate();
                }
                should_rebuild_mask = true;
            }
            Request::SetFocusFollowsMouseEnabled(enabled) => {
                debug!(
                    "focus_follows_mouse temporarily {}",
                    if enabled { "enabled" } else { "disabled" }
                );
                state.focus_follows_mouse_enabled = enabled;
                if enabled {
                    self.reset_mouse_move_sample_gate();
                }
                should_rebuild_mask = true;
            }
            Request::EnableHotkeys => {
                should_rebuild_mask = self.bindings.borrow_mut().enable();
            }
            Request::SetBindingMode(target) => self.transition_binding_mode(&target),
            Request::KeyboardLayoutChanged => {
                should_rebuild_mask = self.bindings.borrow_mut().rebuild();
            }
            Request::ConfigUpdated(new_config) => {
                self.activate_on_hotkey_release
                    .set(new_config.settings.ui.mission_control.activate_on_hotkey_release);
                self.overview_hotkey.set(None);
                state.gesture_settings = super::gesture::Settings::new(&new_config);
                self.update_binding_specs(new_config.binding_mode_specs);
                if !new_config.settings.drag_drop.enabled
                    || new_config.settings.drag_drop != state.mouse_settings
                {
                    self.cancel_captured_drag(&mut state);
                }
                let mouse_hides_on_focus = new_config.settings.mouse_hides_on_focus;
                let focus_follows_mouse_config_enabled = new_config.settings.focus_follows_mouse;
                let mouse_features_enabled = new_config.settings.drag_drop.enabled;
                let disable_hotkey = new_config
                    .settings
                    .focus_follows_mouse_disable_hotkey
                    .clone()
                    .and_then(|spec| spec.to_hotkey());
                *self.disable_hotkey.borrow_mut() = disable_hotkey;
                {
                    let prev_mouse_hides_on_focus = state.mouse_hides_on_focus;
                    let prev_focus_follows_mouse_config_enabled =
                        state.focus_follows_mouse_config_enabled;
                    state.mouse_hides_on_focus = mouse_hides_on_focus;
                    state.mouse_follows_focus = new_config.settings.mouse_follows_focus;
                    state.focus_follows_mouse_config_enabled = focus_follows_mouse_config_enabled;
                    let direction = new_config.settings.horizontal_mouse_warp;
                    if self.horizontal_mouse_warp.replace(direction) != direction {
                        sort_warp_screens(&mut self.warp_screens.borrow_mut(), direction);
                    }
                    state.mouse_features_enabled = mouse_features_enabled;
                    state.mouse_settings = new_config.settings.drag_drop;
                    let prev_active = state.disable_hotkey_active;
                    state.disable_hotkey_active = self
                        .disable_hotkey
                        .borrow()
                        .as_ref()
                        .map(|target| state.compute_disable_hotkey_active(target))
                        .unwrap_or(false);
                    if prev_active && !state.disable_hotkey_active {
                        self.reset_mouse_move_sample_gate();
                    }
                    if prev_focus_follows_mouse_config_enabled
                        != state.focus_follows_mouse_config_enabled
                    {
                        self.reset_mouse_move_sample_gate();
                    }
                    if prev_mouse_hides_on_focus
                        && !state.mouse_hides_on_focus
                        && state.hide_count > 0
                    {
                        debug!("Showing mouse after disabling mouse_hides_on_focus");
                        state.show_mouse();
                    }
                }
                should_rebuild_mask = true;
            }
            Request::ScrollingAvailabilityChanged(modes) => {
                state.scrolling_by_space.clear();
                for (space, mode) in modes {
                    state.scrolling_by_space.insert(space, mode);
                }
                debug!(
                    "Updated layout modes for {} spaces",
                    state.scrolling_by_space.len()
                );
            }
            Request::SetLowPowerMode(enabled) => {
                if state.low_power_mode != enabled {
                    debug!("low_power_mode changed in event tap: {}", enabled);
                    state.low_power_mode = enabled;
                    self.mouse_move_min_interval_ticks.set(mouse_move_sampling_profile(enabled));
                    self.reset_mouse_move_sample_gate();
                }
            }
        }
        if configure_gestures {
            self.gesture_control.configure(
                state.gesture_settings,
                state.event_processing_enabled && !self.mission_control_active.get(),
                state
                    .screen_spaces
                    .iter()
                    .filter_map(|&(frame, space)| {
                        // Missing routes are disabled or not ready, rather than
                        // candidates for the configured default layout.
                        let mode = state.scrolling_by_space.get(&space).copied()?;
                        Some((frame, space, mode))
                    })
                    .collect(),
            );
        }
        drop(state);

        if should_rebuild_mask {
            self.rebuild_event_tap_mask_if_needed(recovery_tx);
        }
    }

    fn refresh_disable_hotkey_state(&self, state: &mut State) {
        let Some(target) = self.disable_hotkey.borrow().as_ref().cloned() else {
            return;
        };
        let prev_active = state.disable_hotkey_active;
        state.disable_hotkey_active = state.compute_disable_hotkey_active(&target);
        if state.disable_hotkey_active != prev_active {
            if !state.disable_hotkey_active {
                self.reset_mouse_move_sample_gate();
            }
        }
    }

    #[inline]
    fn reset_mouse_move_sample_gate(&self) {
        self.mouse_move_last_timestamp.set(None);
        self.deferred_hover.take();
    }

    fn cancel_captured_drag(&self, state: &mut State) {
        let native = state.native_press_screen.take().is_some();
        if state.captured_button.take().is_some() || native {
            state.drag_motion_publisher = None;
            self.events_tx.send(Event::DragCancel);
        }
    }

    fn reconcile_after_tap_reenabled(&self) {
        // A release may have been lost; do not activate from a later unrelated event.
        self.overview_hotkey.set(None);
        self.reset_mouse_move_sample_gate();
        let mut state = self.state.borrow_mut();
        self.reset_gestures();
        self.cancel_captured_drag(&mut state);
        let flags = CGEventSource::flags_state(CGEventSourceStateID::HIDSystemState);
        debug!(?flags, "Event tap was re-enabled; reconciling pressed keys");
        state.reconcile_after_event_tap_reenabled(flags);
        drop(state);
        self.refresh_disable_hotkey_state(&mut self.state.borrow_mut());
    }

    fn overview_contains(&self, point: CGPoint) -> bool {
        self.mission_control_bounds.borrow().iter().any(|r| {
            point.x >= r.min().x
                && point.y >= r.min().y
                && point.x < r.max().x
                && point.y < r.max().y
        })
    }

    fn on_event(
        &self,
        event_type: CGEventType,
        event: &CGEvent,
        proxy: Option<CGEventTapProxy>,
    ) -> bool {
        if event_type != CGEventType::MouseMoved {
            self.deferred_hover.take();
        }
        if self.mission_control_active.get()
            && matches!(
                event_type,
                CGEventType::LeftMouseDown
                    | CGEventType::LeftMouseUp
                    | CGEventType::LeftMouseDragged
                    | CGEventType::RightMouseDown
                    | CGEventType::RightMouseUp
                    | CGEventType::RightMouseDragged
                    | CGEventType::MouseMoved
                    | CGEventType::ScrollWheel
            )
        {
            let point = CGEvent::location(Some(event));
            let inside = self.overview_contains(point);
            let (down, up) = match event_type {
                CGEventType::LeftMouseDown => (1, 0),
                CGEventType::RightMouseDown => (2, 0),
                CGEventType::LeftMouseUp => (0, 1),
                CGEventType::RightMouseUp => (0, 2),
                _ => (0, 0),
            };
            let captured = self.overview_buttons.get() != 0
                && matches!(
                    event_type,
                    CGEventType::LeftMouseDragged
                        | CGEventType::RightMouseDragged
                        | CGEventType::LeftMouseUp
                        | CGEventType::RightMouseUp
                );
            if !inside && !captured {
                if down != 0 {
                    self.send_overview(super::mission_control::Event::Dismiss);
                } else if event_type == CGEventType::MouseMoved {
                    self.send_overview(super::mission_control::Event::Input(
                        super::mission_control::Input::Move(point),
                    ));
                }
                return true;
            }
            self.overview_buttons.set((self.overview_buttons.get() | down) & !up);
        }
        match event_type {
            ty if ty.0 == gesture::CGS_EVENT_GESTURE || ty.0 == gesture::CGS_EVENT_DOCK_CONTROL => {
                if self.mission_control_active.get() {
                    if !self.overview_contains(CGEvent::location(Some(event))) {
                        return true;
                    }
                    if ty.0 == gesture::CGS_EVENT_GESTURE
                        && let Some(native) = NSEvent::eventWithCGEvent(event)
                    {
                        let point = CGEvent::location(Some(event));
                        let input = match native.r#type() {
                            NSEventType::Magnify => {
                                let factor = 1. + native.magnification();
                                (factor.is_finite() && factor > 0.).then_some(
                                    super::mission_control::Input::Magnify { point, factor },
                                )
                            }
                            NSEventType::SmartMagnify => {
                                Some(super::mission_control::Input::Click(point))
                            }
                            _ => None,
                        };
                        if let Some(input) = input {
                            self.send_overview(super::mission_control::Event::Input(input));
                        }
                    }
                    false
                } else {
                    self.native_gesture_forward(ty, event, proxy)
                }
            }
            CGEventType::KeyDown | CGEventType::KeyUp | CGEventType::FlagsChanged => {
                if event::is_wm_synthetic_event(event) {
                    return true;
                }
                if event_type == CGEventType::KeyDown {
                    self.events_tx.send(Event::KeyboardInput);
                }
                let modifier_pressed = event_type == CGEventType::FlagsChanged
                    && key_code_from_event(event).is_some_and(|key| {
                        modifier_key_is_active(CGEvent::flags(Some(event)), key)
                    });
                if event_type == CGEventType::KeyDown || modifier_pressed {
                    let state = self.state.borrow();
                    if state.event_processing_enabled && state.mouse_follows_focus {
                        self.events_tx.send(Event::PointerFocusIntent(None, Instant::now()));
                    }
                }
                if event_type == CGEventType::KeyDown && self.mission_control_active.get() {
                    let keycode = CGEvent::integer_value_field(
                        Some(event),
                        CGEventField::KeyboardEventKeycode,
                    ) as u16;
                    if let Some(input) = super::mission_control::Input::from_keycode(
                        keycode,
                        CGEvent::flags(Some(event)),
                    ) {
                        let configured_hotkey =
                            key_code_from_event(event).is_some_and(|key_code| {
                                let state = self.state.borrow();
                                let hotkey = Hotkey::new(
                                    modifiers_from_flags_with_keys(
                                        CGEvent::flags(Some(event)),
                                        &state.pressed_keys,
                                    ),
                                    key_code,
                                );
                                self.bindings.borrow().commands(&hotkey).is_some()
                            });
                        if !configured_hotkey {
                            if matches!(
                                input,
                                super::mission_control::Input::Dismiss
                                    | super::mission_control::Input::Activate
                            ) {
                                self.overview_hotkey.set(None);
                            }
                            self.send_overview(super::mission_control::Event::Input(input));
                            return false;
                        }
                    }
                }
                self.handle_keyboard_event(event_type, event, &mut self.state.borrow_mut())
            }
            CGEventType::ScrollWheel if self.mission_control_active.get() => {
                let continuous = CGEvent::integer_value_field(
                    Some(event),
                    CGEventField::ScrollWheelEventIsContinuous,
                ) != 0;
                let (x, y, scale) = if continuous {
                    (
                        CGEventField::ScrollWheelEventPointDeltaAxis2,
                        CGEventField::ScrollWheelEventPointDeltaAxis1,
                        1.0,
                    )
                } else {
                    (
                        CGEventField::ScrollWheelEventDeltaAxis2,
                        CGEventField::ScrollWheelEventDeltaAxis1,
                        16.0,
                    )
                };
                let flags = CGEvent::flags(Some(event));
                let point = CGEvent::location(Some(event));
                let delta = overview_scroll_delta(
                    CGPoint::new(
                        CGEvent::double_value_field(Some(event), x) * scale,
                        CGEvent::double_value_field(Some(event), y) * scale,
                    ),
                    flags,
                );
                let input =
                    if flags.intersects(CGEventFlags::MaskCommand | CGEventFlags::MaskControl) {
                        super::mission_control::Input::Zoom { point, delta }
                    } else {
                        super::mission_control::Input::Scroll { point, delta }
                    };
                self.send_overview(super::mission_control::Event::Input(input));
                false
            }
            CGEventType::ScrollWheel => self.native_gesture_forward(event_type, event, proxy),
            CGEventType::MouseMoved => self.on_mouse_moved(event, CGEvent::location(Some(event))),
            CGEventType::LeftMouseDragged | CGEventType::RightMouseDragged => {
                if self.mission_control_active.get() && event_type == CGEventType::LeftMouseDragged
                {
                    self.send_overview(super::mission_control::Event::Input(
                        super::mission_control::Input::PointerDrag(CGEvent::location(Some(event))),
                    ));
                    // Keep the hardware cursor moving without delivering a drag to apps.
                    CGEvent::set_type(Some(event), CGEventType::MouseMoved);
                    return true;
                }
                if self.mission_control_active.get() {
                    self.send_overview(super::mission_control::Event::Input(
                        super::mission_control::Input::Pan(CGEvent::location(Some(event))),
                    ));
                    CGEvent::set_type(Some(event), CGEventType::MouseMoved);
                    return true;
                }
                let button = if event_type == CGEventType::LeftMouseDragged {
                    crate::actor::drag::MouseButton::Left
                } else {
                    crate::actor::drag::MouseButton::Right
                };
                let point = self
                    .maybe_horizontal_mouse_warp(event)
                    .unwrap_or_else(|| CGEvent::location(Some(event)));
                let mut state = self.state.borrow_mut();
                let captured = state.captured_button == Some(button);
                let mut crossed = false;
                if button == crate::actor::drag::MouseButton::Left
                    && state.native_press_screen.is_some_and(|screen| !screen.contains(point))
                    && let Some(screen) =
                        self.warp_screens.borrow().iter().copied().find(|s| s.contains(point))
                {
                    state.native_press_screen = Some(screen);
                    crossed = true;
                }
                if captured || crossed || self.native_motion_active.load(Ordering::Acquire) {
                    let publisher =
                        state.drag_motion_publisher.get_or_insert_with(Default::default);
                    if publisher.publish(crate::actor::drag::DragMotion { point }) {
                        self.events_tx.send(Event::DragMotionPending(publisher.clone()));
                    }
                }
                !captured
            }
            CGEventType::LeftMouseDown | CGEventType::RightMouseDown => {
                let mut state = self.state.borrow_mut();
                if state.hide_count > 0 {
                    state.show_mouse();
                }
                if self.mission_control_active.get() && event_type == CGEventType::LeftMouseDown {
                    self.send_overview(super::mission_control::Event::Input(
                        super::mission_control::Input::PointerDown(CGEvent::location(Some(event))),
                    ));
                    return false;
                }
                if self.mission_control_active.get() {
                    self.send_overview(super::mission_control::Event::Input(
                        super::mission_control::Input::BeginPan(CGEvent::location(Some(event))),
                    ));
                    return false;
                }
                let button = if event_type == CGEventType::LeftMouseDown {
                    crate::actor::drag::MouseButton::Left
                } else {
                    crate::actor::drag::MouseButton::Right
                };
                let action = if button == crate::actor::drag::MouseButton::Left {
                    state.mouse_settings.action1
                } else {
                    state.mouse_settings.action2
                };
                if state.mouse_features_enabled
                    && action != MouseAction::None
                    && mouse_modifier_held(
                        state.mouse_settings.modifier,
                        CGEvent::flags(Some(event)),
                    )
                {
                    state.captured_button = Some(button);
                    let point = CGEvent::location(Some(event));
                    self.events_tx.send(Event::ModifierMouseDown {
                        button,
                        point,
                        window: window_server::get_window_at_point(point),
                        action,
                    });
                    return false;
                }
                let track_drag = button == crate::actor::drag::MouseButton::Left
                    && state.mouse_features_enabled
                    && self.warp_screens.borrow().len() > 1;
                let track_focus = state.event_processing_enabled && state.mouse_follows_focus;
                if track_drag || track_focus {
                    let point = CGEvent::location(Some(event));
                    let window = if track_drag {
                        window_server::get_window_at_point(point)
                    } else {
                        window_server::window_under_cursor()
                    };
                    if track_drag {
                        let hit =
                            window.and_then(|id| Some((id, window_server::window_frame(id)?)));
                        state.native_press_screen = hit.and_then(|_| {
                            self.warp_screens.borrow().iter().copied().find(|s| s.contains(point))
                        });
                        self.events_tx.send(Event::NativeMouseDown(hit));
                    }
                    if track_focus {
                        self.events_tx.send(Event::PointerFocusIntent(window, Instant::now()));
                    }
                }
                true
            }
            CGEventType::LeftMouseUp | CGEventType::RightMouseUp => {
                if event_type == CGEventType::LeftMouseUp {
                    self.state.borrow_mut().native_press_screen = None;
                }
                self.state.borrow_mut().drag_motion_publisher = None;
                if event_type == CGEventType::LeftMouseUp && self.mission_control_active.get() {
                    self.send_overview(super::mission_control::Event::Input(
                        super::mission_control::Input::PointerUp(CGEvent::location(Some(event))),
                    ));
                    return false;
                }
                if self.mission_control_active.get() {
                    self.send_overview(super::mission_control::Event::Input(
                        super::mission_control::Input::EndPan(CGEvent::location(Some(event))),
                    ));
                    return false;
                }
                let button = if event_type == CGEventType::LeftMouseUp {
                    crate::actor::drag::MouseButton::Left
                } else {
                    crate::actor::drag::MouseButton::Right
                };
                let point = CGEvent::location(Some(event));
                let captured = self.state.borrow().captured_button == Some(button);
                if captured {
                    self.events_tx
                        .send(Event::DragMotion(crate::actor::drag::DragMotion { point }));
                    self.state.borrow_mut().captured_button = None;
                }
                // Native AX moves/resizes acquire drag state even with drag/drop disabled.
                // Always deliver releases so that state cannot keep layout writes blocked.
                self.events_tx.send(Event::MouseReleased { button, point });
                !captured
            }
            _ => true,
        }
    }

    fn finish_overview_hotkey(&self) {
        let Some(hotkey) = self.overview_hotkey.get() else {
            return;
        };
        let modifiers = CGEventFlags::MaskCommand
            | CGEventFlags::MaskControl
            | CGEventFlags::MaskAlternate
            | CGEventFlags::MaskShift
            | CGEventFlags::MaskSecondaryFn;
        if self.mission_control_active.get()
            && hotkey.trigger.is_none()
            && !hotkey.flags.intersects(modifiers)
        {
            self.overview_hotkey.set(None);
            self.send_overview(super::mission_control::Event::Input(
                super::mission_control::Input::Activate,
            ));
        }
    }

    fn send_overview(&self, event: super::mission_control::Event) {
        if let Some(tx) = &*self.mission_control_tx.borrow() {
            tx.send(event);
        }
    }

    /// Handle mouse moves without running the generic mouse/keyboard path.
    ///
    /// Mouse moves are usually the most frequent events delivered to this tap.
    /// In particular, do not read CGEvent flags for every hardware event: the
    /// keyboard and flags-changed events already maintain modifier state, and
    /// the sampled move path below is sufficient as a recovery check.
    fn on_mouse_moved(&self, event: &CGEvent, loc: CGPoint) -> bool {
        let mut state = self.state.borrow_mut();
        if !state.event_processing_enabled && !self.mission_control_active.get() {
            return true;
        }
        if state.hide_count > 0 {
            state.show_mouse();
        }
        self.mouse_location.set(loc);
        if self.mission_control_active.get() {
            self.send_overview(super::mission_control::Event::Input(
                super::mission_control::Input::Move(loc),
            ));
            return true;
        }

        // Recover modifier state at the sampled rate instead of once per raw
        // mouse event. Normal modifier transitions arrive through
        // FlagsChanged; this is only the defensive reconciliation path for
        // events lost while macOS UI interrupts the tap.
        if self.disable_hotkey.borrow().is_some() || state.mouse_features_enabled {
            let flags = CGEvent::flags(Some(event));
            if flags != state.current_flags {
                state.current_flags = flags;
                state.reconcile_modifier_keys();
                self.refresh_disable_hotkey_state(&mut state);
            }
        }

        if self.hover_enabled(&state) {
            // Secondary pointer consumers above do not participate in focus
            // suppression or window resolution.
            drop(state);
            _ = self
                .mouse_focus_publisher
                .publish(&self.events_tx, CGEvent::timestamp(Some(event)));
        }

        true
    }

    fn hover_enabled(&self, state: &State) -> bool {
        state.event_processing_enabled
            && !self.mission_control_active.get()
            && state.focus_follows_mouse_config_enabled
            && state.focus_follows_mouse_enabled
            && !state.disable_hotkey_active
            && state.captured_button.is_none()
            && !mouse_modifier_held(state.mouse_settings.modifier, state.current_flags)
    }

    fn defer_hover(
        &self,
        timestamp: u64,
        recovery_tx: &tokio::sync::mpsc::UnboundedSender<Recovery>,
    ) {
        let state = self.state.borrow();
        if !self.hover_enabled(&state) {
            self.deferred_hover.take();
            return;
        }
        if let Some(mut sample) = self.deferred_hover.get() {
            sample.timestamp = timestamp;
            self.deferred_hover.set(Some(sample));
        } else {
            self.deferred_hover.set(Some(DeferredHover {
                timestamp,
                deadline: Instant::now() + mouse_move_sampling_duration(state.low_power_mode),
            }));
            let _ = recovery_tx.send(Recovery::HoverDeferred);
        }
    }

    fn flush_deferred_hover(&self) {
        let Some(sample) = self.deferred_hover.take() else {
            return;
        };
        if !self.hover_enabled(&self.state.borrow()) {
            return;
        }
        self.mouse_move_last_timestamp.set(Some(event::hid_event_timestamp_now()));
        let _ = self.mouse_focus_publisher.publish(&self.events_tx, sample.timestamp);
    }

    fn maybe_horizontal_mouse_warp(&self, event: &CGEvent) -> Option<CGPoint> {
        self.horizontal_mouse_warp.get()?;
        if !self.state.borrow().event_processing_enabled {
            return None;
        }
        let point = CGEvent::location(Some(event));
        let delta = CGEvent::integer_value_field(Some(event), CGEventField::MouseEventDeltaX);
        let target = horizontal_warp_target(&self.warp_screens.borrow(), point, delta)?;
        if let Err(error) = event::warp_mouse(target) {
            warn!(?error, "Horizontal mouse warp failed");
            return None;
        }
        CGEvent::set_location(Some(event), target);
        Some(target)
    }

    #[inline]
    fn admit_mouse_move(&self, event: &CGEvent) -> Option<CGPoint> {
        let timestamp = CGEvent::timestamp(Some(event));
        let last_timestamp = self.mouse_move_last_timestamp.get();
        if last_timestamp.is_some_and(|last| {
            timestamp
                .checked_sub(last)
                .is_some_and(|elapsed| elapsed < self.mouse_move_min_interval_ticks.get())
        }) {
            return None;
        }
        self.deferred_hover.take();
        self.mouse_move_last_timestamp.set(Some(timestamp));
        Some(CGEvent::location(Some(event)))
    }

    fn handle_keyboard_event(
        &self,
        event_type: CGEventType,
        event: &CGEvent,
        state: &mut State,
    ) -> bool {
        let key_code_opt = key_code_from_event(event);

        // FlagsChanged must be interpreted using the flags from this event,
        // rather than the previous event's modifier state.
        let flags = CGEvent::flags(Some(event));
        state.current_flags = flags;
        if let Some(mut hotkey) = self.overview_hotkey.get() {
            if event_type == CGEventType::KeyUp && hotkey.trigger == key_code_opt {
                hotkey.trigger = None;
            }
            hotkey.flags = flags;
            self.overview_hotkey.set(Some(hotkey));
            self.finish_overview_hotkey();
        }

        if let Some(key_code) = key_code_opt {
            match event_type {
                CGEventType::KeyDown => {
                    if self
                        .disable_hotkey
                        .borrow()
                        .as_ref()
                        .is_some_and(|key| key.key_code == key_code)
                    {
                        state.note_key_down(key_code);
                    }
                }
                CGEventType::KeyUp => state.note_key_up(key_code),
                CGEventType::FlagsChanged => state.note_flags_changed(key_code),
                _ => {}
            }
        }
        self.refresh_disable_hotkey_state(state);

        if event_type == CGEventType::KeyDown {
            if let Some(key_code) = key_code_opt {
                let hotkey = Hotkey::new(
                    modifiers_from_flags_with_keys(state.current_flags, &state.pressed_keys),
                    key_code,
                );
                let bindings = self.bindings.borrow();
                if let Some(commands) = bindings.commands(&hotkey) {
                    // A held key generates repeated KeyDown events. Hotkeys
                    // are press-triggered, so dispatching those repeats can
                    // execute a command over and over. This is especially
                    // surprising for workspace_auto_back_and_forth, where
                    // each repeat toggles back to the other workspace.
                    let is_repeat = CGEvent::integer_value_field(
                        Some(event),
                        CGEventField::KeyboardEventAutorepeat,
                    ) != 0;
                    if is_repeat {
                        return false;
                    }
                    if commands.iter().any(|cmd| {
                        matches!(
                            cmd,
                            WmCommand::Wm(
                                wm_controller::WmCmd::ShowMissionControlAll
                                    | wm_controller::WmCmd::ShowMissionControlCurrent
                            )
                        )
                    }) {
                        self.overview_hotkey.set(
                            (self.activate_on_hotkey_release.get()
                                && !self.mission_control_active.get())
                            .then_some(OverviewHotkey { trigger: Some(key_code), flags }),
                        );
                    } else if commands.iter().any(|cmd| {
                        matches!(cmd, WmCommand::Wm(wm_controller::WmCmd::DismissMissionControl))
                    }) {
                        self.overview_hotkey.set(None);
                    }
                    for cmd in commands {
                        if self.mission_control_active.get()
                            && let Some(input) = super::mission_control::Input::from_command(cmd)
                        {
                            self.send_overview(super::mission_control::Event::Input(input));
                            continue;
                        }
                        match cmd {
                            WmCommand::Wm(wm_controller::WmCmd::BindingMode(target)) => {
                                self.transition_binding_mode(target);
                            }
                            WmCommand::ReactorCommand(command) => {
                                self.events_tx.send(Event::Command(command.clone()))
                            }
                            _ => self.wm_sender.send(WmEvent::Command(cmd.clone())),
                        }
                    }
                    return false;
                }
            }
        }

        true
    }

    fn update_binding_specs(&self, specs: BindingModeSpecs) {
        if let Some(mode) = self.bindings.borrow_mut().update(specs) {
            self.events_tx.send(Event::BindingModeChanged { mode });
        }
    }

    fn transition_binding_mode(&self, target: &str) {
        if self.bindings.borrow().select(target) {
            self.events_tx.send(Event::BindingModeChanged { mode: target.to_owned() });
        }
    }
}

fn overview_scroll_delta(delta: CGPoint, flags: CGEventFlags) -> CGPoint {
    if flags.contains(CGEventFlags::MaskShift) {
        CGPoint::new(
            if delta.y.abs() >= delta.x.abs() {
                delta.y
            } else {
                delta.x
            },
            0.0,
        )
    } else {
        delta
    }
}

unsafe extern "C-unwind" fn input_callback(
    proxy: CGEventTapProxy,
    event_type: CGEventType,
    event_ref: core::ptr::NonNull<CGEvent>,
    user_info: *mut std::ffi::c_void,
) -> *mut CGEvent {
    if user_info.is_null() {
        return event_ref.as_ptr();
    }
    let ctx = unsafe { &*(user_info as *const CallbackCtx) };
    let event = unsafe { event_ref.as_ref() };

    let this = unsafe { &*ctx.this };
    let mouse_point = if event_type == CGEventType::MouseMoved {
        let warped = if this.mission_control_active.get() {
            None
        } else {
            this.maybe_horizontal_mouse_warp(event)
        };
        match this.admit_mouse_move(event) {
            Some(point) => Some(warped.unwrap_or(point)),
            None => {
                this.defer_hover(CGEvent::timestamp(Some(event)), &ctx.recovery_tx);
                return event_ref.as_ptr();
            }
        }
    } else {
        None
    };

    let was_holding = this.gesture_filter.borrow().hold_deadline().is_some();
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        if let Some(point) = mouse_point {
            this.on_mouse_moved(event, point)
        } else {
            this.on_event(event_type, event, Some(proxy))
        }
    }));

    if !was_holding && this.gesture_filter.borrow().hold_deadline().is_some() {
        let _ = ctx.recovery_tx.send(Recovery::NativeGestureHeld);
    }
    match result {
        Ok(true) => event_ref.as_ptr(),
        Ok(false) => core::ptr::null_mut(),
        Err(_) => event_ref.as_ptr(),
    }
}

#[cfg(not(test))]
unsafe extern "C-unwind" fn event_tap_reenabled(user_info: *mut std::ffi::c_void) {
    if user_info.is_null() {
        return;
    }
    let ctx = unsafe { &*(user_info as *const CallbackCtx) };
    if std::panic::catch_unwind(AssertUnwindSafe(|| {
        unsafe { &*ctx.this }.reconcile_after_tap_reenabled()
    }))
    .is_err()
    {
        error!("Panic while reconciling input state after event tap recovery");
    }
}

#[cfg(not(test))]
unsafe extern "C-unwind" fn event_tap_invalidated(user_info: *mut std::ffi::c_void) {
    if user_info.is_null() {
        return;
    }
    let ctx = unsafe { &*(user_info as *const CallbackCtx) };
    let _ = ctx.recovery_tx.send(Recovery::TapInvalidated(ctx.tap_generation));
}

impl State {
    fn hide_mouse(&mut self) {
        #[cfg(not(test))]
        if let Err(e) = event::hide_mouse() {
            warn!("Failed to hide mouse: {e:?}");
        }
        self.hide_count += 1;
    }

    fn show_mouse(&mut self) {
        while self.hide_count > 0 {
            #[cfg(not(test))]
            if let Err(e) = event::show_mouse() {
                warn!("Failed to show mouse: {e:?}");
            }
            self.hide_count -= 1;
        }
    }

    fn note_key_down(&mut self, key_code: KeyCode) { self.pressed_keys.insert(key_code); }

    fn note_key_up(&mut self, key_code: KeyCode) { self.pressed_keys.remove(&key_code); }

    fn note_flags_changed(&mut self, key_code: KeyCode) {
        if !is_modifier_key(key_code) {
            return;
        }
        // Use the device-dependent side bit; the family-wide mask cannot
        // distinguish (for example) AltLeft from AltRight.
        if modifier_key_is_active(self.current_flags, key_code) {
            self.pressed_keys.insert(key_code);
        } else {
            self.pressed_keys.remove(&key_code);
        }
    }

    fn reconcile_modifier_keys(&mut self) {
        self.pressed_keys.retain(|key| {
            if is_modifier_key(*key) {
                modifier_key_is_active(self.current_flags, *key)
            } else {
                true // non-modifier keys are not reconciled here
            }
        });
    }

    fn reconcile_after_event_tap_reenabled(&mut self, flags: CGEventFlags) {
        // Any key-up may have occurred while the tap was disabled. Discard the
        // edge-triggered cache and use the authoritative live modifier state.
        self.pressed_keys.clear();
        self.current_flags = flags;
    }

    fn compute_disable_hotkey_active(&self, target: &Hotkey) -> bool {
        let active_mods = modifiers_from_flags_with_keys(self.current_flags, &self.pressed_keys);

        let check_modifier = |left: Modifiers, right: Modifiers| -> bool {
            let target_has_left = target.modifiers.contains(left);
            let target_has_right = target.modifiers.contains(right);
            let active_has_left = active_mods.contains(left);
            let active_has_right = active_mods.contains(right);

            if target_has_left && target_has_right {
                active_has_left || active_has_right
            } else if target_has_left {
                active_has_left
            } else if target_has_right {
                active_has_right
            } else {
                true
            }
        };

        let shift_ok = check_modifier(Modifiers::SHIFT_LEFT, Modifiers::SHIFT_RIGHT);
        let ctrl_ok = check_modifier(Modifiers::CONTROL_LEFT, Modifiers::CONTROL_RIGHT);
        let alt_ok = check_modifier(Modifiers::ALT_LEFT, Modifiers::ALT_RIGHT);
        let meta_ok = check_modifier(Modifiers::META_LEFT, Modifiers::META_RIGHT);

        if !(shift_ok && ctrl_ok && alt_ok && meta_ok) {
            return false;
        }

        self.base_key_active(target.key_code)
    }

    fn base_key_active(&self, key_code: KeyCode) -> bool {
        if is_modifier_key(key_code) {
            modifier_key_is_active(self.current_flags, key_code)
        } else {
            self.pressed_keys.contains(&key_code)
        }
    }
}

/// Single modifiers match while held; combinations reject extra modifiers, including Fn.
/// As with hotkeys, Caps Lock is ignored and either a family or left/right bit counts.
fn mouse_modifier_held(modifier: MouseModifier, flags: CGEventFlags) -> bool {
    match modifier {
        MouseModifier::Fn => flags.contains(CGEventFlags::MaskSecondaryFn),
        MouseModifier::Keys(keys) => {
            let held = modifiers_from_flags(flags);

            if keys.family_count() == 1 {
                held.contains(keys)
            } else {
                held == keys && !flags.contains(CGEventFlags::MaskSecondaryFn)
            }
        }
    }
}

#[inline]
fn mouse_move_sampling_profile(low_power_mode: bool) -> u64 {
    let interval_ns = mouse_move_sampling_duration(low_power_mode).as_nanos() as u64;
    // HID CGEvent timestamps use Mach ticks, unlike Session timestamps.
    // Convert the interval during configuration, not each hardware event.
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> i32;
    }
    let mut timebase = Timebase { numer: 0, denom: 0 };
    let status = unsafe { mach_timebase_info(&mut timebase) };
    assert!(status == 0 && timebase.numer != 0 && timebase.denom != 0);
    interval_in_ticks(interval_ns, timebase.numer, timebase.denom)
}

fn mouse_move_sampling_duration(low_power_mode: bool) -> Duration {
    Duration::from_nanos(if low_power_mode {
        MOUSE_MOVE_MIN_INTERVAL_NS_LOW_POWER
    } else {
        MOUSE_MOVE_MIN_INTERVAL_NS_NORMAL
    })
}

const WARP_EDGE_THRESHOLD: f64 = 3.0;
const WARP_LANDING_INSET: f64 = 6.0;

fn sort_warp_screens(screens: &mut [CGRect], direction: Option<HorizontalMouseWarp>) {
    screens.sort_by(|a, b| {
        let order = a
            .origin
            .y
            .total_cmp(&b.origin.y)
            .then_with(|| a.origin.x.total_cmp(&b.origin.x));
        if direction == Some(HorizontalMouseWarp::BottomToTop) {
            order.reverse()
        } else {
            order
        }
    });
}

fn horizontal_warp_target(screens: &[CGRect], point: CGPoint, delta_x: i64) -> Option<CGPoint> {
    if delta_x == 0 {
        return None;
    }
    let index = screens.iter().position(|screen| {
        point.x >= screen.origin.x
            && point.x < screen.origin.x + screen.size.width
            && point.y >= screen.origin.y
            && point.y < screen.origin.y + screen.size.height
    })?;
    let source = screens[index];
    let right = delta_x > 0;
    if right && point.x < source.origin.x + source.size.width - WARP_EDGE_THRESHOLD
        || !right && point.x > source.origin.x + WARP_EDGE_THRESHOLD
    {
        return None;
    }
    let target = *screens.get(if right {
        index.checked_add(1)?
    } else {
        index.checked_sub(1)?
    })?;
    // Keep the same distance from the top; a shorter target has no crossing below its bottom.
    let y = target.origin.y + point.y - source.origin.y;
    if y < target.origin.y || y >= target.origin.y + target.size.height {
        return None;
    }
    // Inset the landing point so a following reverse movement cannot immediately warp back.
    let inset = WARP_LANDING_INSET.min((target.size.width / 2.0).max(0.0));
    Some(CGPoint::new(
        if right {
            target.origin.x + inset
        } else {
            target.origin.x + target.size.width - inset
        },
        y,
    ))
}

fn interval_in_ticks(nanoseconds: u64, numer: u32, denom: u32) -> u64 {
    (nanoseconds * u64::from(denom)).div_ceil(u64::from(numer)).max(1)
}

// AX drag acquisition reads live HID button state. Only an active drag needs release
// events; dragged events add no information. KeyUp releases keyed disable shortcuts.
fn build_event_mask(
    key_down_enabled: bool,
    flags_enabled: bool,
    mouse_move_enabled: bool,
    buttons_enabled: bool,
    release_enabled: bool,
    key_up_enabled: bool,
) -> CGEventMask {
    let mut mask = 0;
    if buttons_enabled {
        for ty in [CGEventType::LeftMouseDown, CGEventType::RightMouseDown] {
            mask |= 1u64 << ty.0;
        }
    }
    if release_enabled {
        mask |= (1u64 << CGEventType::LeftMouseUp.0) | (1u64 << CGEventType::RightMouseUp.0);
    }
    if key_up_enabled {
        mask |= 1u64 << CGEventType::KeyUp.0;
    }
    if mouse_move_enabled {
        mask |= 1u64 << CGEventType::MouseMoved.0;
    }
    if key_down_enabled {
        mask |= 1u64 << CGEventType::KeyDown.0;
    }
    if flags_enabled {
        mask |= 1u64 << CGEventType::FlagsChanged.0;
    }
    mask
}

/// Map `cursor` from its spot in `from` to the same spot in `to`, or `to`'s
/// center when the cursor is not inside `from`.
fn relative_point(cursor: Option<CGPoint>, from: Option<CGRect>, to: CGRect) -> CGPoint {
    use crate::sys::geometry::CGRectExt;
    match (cursor, from) {
        (Some(p), Some(from))
            if from.size.width > 0. && from.size.height > 0. && from.contains(p) =>
        {
            CGPoint::new(
                to.origin.x + (p.x - from.origin.x) / from.size.width * to.size.width,
                to.origin.y + (p.y - from.origin.y) / from.size.height * to.size.height,
            )
        }
        _ => to.mid(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_pointer_clips_to_usable_screen_and_current_frame() {
        use objc2_core_foundation::CGSize;
        let usable = CGRect::new(CGPoint::new(0., 30.), CGSize::new(1000., 700.));
        let current = CGRect::new(CGPoint::new(100., 100.), CGSize::new(500., 500.));
        let destination = CGRect::new(CGPoint::new(-200., -100.), CGSize::new(600., 500.));
        let focus = FocusPointer::for_window(None, current, destination, usable).unwrap();
        assert_eq!(
            focus.visible,
            CGRect::new(CGPoint::new(0., 30.), CGSize::new(400., 370.))
        );
        assert_eq!(
            focus.retain,
            CGRect::new(CGPoint::new(100., 100.), CGSize::new(300., 300.))
        );
        assert_eq!(focus.warp_point(None, None), Some(CGPoint::new(200., 215.)));
        assert!(
            FocusPointer::for_window(
                None,
                current,
                CGRect::new(CGPoint::new(1100., 100.), CGSize::new(200., 200.)),
                usable,
            )
            .is_none()
        );
    }

    #[test]
    fn focus_pointer_retains_only_the_exposed_destination() {
        use objc2_core_foundation::CGSize;
        let window = window_server::WindowServerId::new(41);
        let visible = CGRect::new(CGPoint::new(100., 20.), CGSize::new(300., 200.));
        let retain = CGRect::new(CGPoint::new(180., 20.), CGSize::new(100., 200.));
        let focus = FocusPointer {
            window: Some(window),
            visible,
            retain,
        };
        let inside = CGPoint::new(210., 80.);
        assert_eq!(focus.warp_point(Some(inside), Some(window)), None);
        for (cursor, exposed) in [
            (Some(inside), Some(window_server::WindowServerId::new(42))),
            (Some(inside), None),
            (Some(CGPoint::new(120., 80.)), Some(window)),
            (Some(CGPoint::new(500., 80.)), Some(window)),
            (None, Some(window)),
        ] {
            assert_eq!(focus.warp_point(cursor, exposed), Some(visible.mid()));
        }
        assert_eq!(
            FocusPointer { window: None, ..focus }.warp_point(Some(inside), None),
            Some(visible.mid())
        );
        assert_eq!(
            FocusPointer { retain: CGRect::ZERO, ..focus }
                .warp_point(Some(CGPoint::ZERO), Some(window)),
            Some(visible.mid())
        );
    }

    #[test]
    fn focus_requests_leave_the_cursor_visible_and_in_place_during_a_drag() {
        let (input, _, _) = input();
        let (recovery, _) = tokio::sync::mpsc::unbounded_channel();
        let cursor = CGPoint::new(150., 250.);
        let target = CGPoint::new(800., 600.);
        let visible = CGRect::new(target, objc2_core_foundation::CGSize::new(200., 200.));
        input.mouse_location.set(cursor);
        input.state.borrow_mut().mouse_hides_on_focus = true;
        window_server::set_cursor_location_override(Some(cursor));

        event::TEST_MOUSE_STATE.set(event::MouseState::Down);
        for request in [
            Request::HideOnFocus,
            Request::Warp(target),
            Request::WarpRelative { from: None, to: visible },
            Request::FocusPointer(FocusPointer {
                window: None,
                visible,
                retain: visible,
            }),
            Request::EnforceHidden,
        ] {
            if matches!(request, Request::EnforceHidden) {
                input.state.borrow_mut().hide_count = 1;
            }
            input.on_request(request, &recovery);
            assert_eq!(input.state.borrow().hide_count, 0);
            assert_eq!(input.mouse_location.get(), cursor);
        }
        event::TEST_MOUSE_STATE.set(event::MouseState::Up);
        input.on_request(Request::Warp(target), &recovery);
        assert_eq!(input.state.borrow().hide_count, 1);
        assert_eq!(input.mouse_location.get(), target);
        window_server::set_cursor_location_override(None);
    }

    #[test]
    fn focus_pointer_keeps_cursor_and_hidden_state_without_warping() {
        use objc2_core_foundation::CGSize;
        let window = window_server::WindowServerId::new(41);
        let visible = CGRect::new(CGPoint::new(100., 20.), CGSize::new(300., 200.));
        let cursor = CGPoint::new(140., 70.);
        let (input, _, mut events) = input();
        input.mouse_location.set(cursor);
        {
            let mut state = input.state.borrow_mut();
            state.event_processing_enabled = true;
            state.focus_follows_mouse_config_enabled = true;
            state.mouse_hides_on_focus = true;
            state.hide_count = 1;
        }
        window_server::set_cursor_location_override(Some(cursor));
        window_server::set_window_at_point_regions(Some(vec![(visible, window)]));
        let (recovery_tx, _) = tokio::sync::mpsc::unbounded_channel();
        input.on_request(
            Request::FocusPointer(FocusPointer {
                window: Some(window),
                visible,
                retain: visible,
            }),
            &recovery_tx,
        );
        assert_eq!(input.mouse_location.get(), cursor);
        assert_eq!(input.state.borrow().hide_count, 1);
        let motion = CGEvent::new(None).unwrap();
        CGEvent::set_timestamp(Some(&motion), 1);
        input.on_event(CGEventType::MouseMoved, &motion, None);
        assert!(
            events.try_recv().is_err(),
            "stale hover must not undo keyboard focus"
        );
        window_server::set_cursor_location_override(None);
        window_server::set_window_at_point_regions(None);
        input.state.borrow_mut().hide_count = 0;
    }

    #[test]
    fn relative_warp_keeps_cursor_spot_or_centers() {
        use objc2_core_foundation::CGSize;
        let from = CGRect::new(CGPoint::new(100., 100.), CGSize::new(200., 100.));
        let to = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(800., 600.));
        let inside = Some(CGPoint::new(150., 175.));
        assert_eq!(relative_point(inside, Some(from), to), CGPoint::new(1200., 450.));
        assert_eq!(relative_point(Some(CGPoint::ZERO), Some(from), to), to.mid());
        assert_eq!(relative_point(inside, None, to), to.mid());
        assert_eq!(relative_point(None, Some(from), to), to.mid());
    }

    #[test]
    fn native_hold_timeout_does_not_reject_a_slow_physical_stroke() {
        let (input, _, _) = input();
        *input.gesture_control.ownership_guard() = gesture::Ownership {
            session: 1,
            owner: gesture::Owner::Undecided,
            consume: true,
            touching: true,
            dock_owner: None,
        };
        let event = |phase| {
            let event = CGEvent::new_scroll_wheel_event2(
                None,
                objc2_core_graphics::CGScrollEventUnit::Pixel,
                2,
                0,
                0,
                0,
            )
            .unwrap();
            CGEvent::set_integer_value_field(
                Some(&event),
                CGEventField::ScrollWheelEventScrollPhase,
                phase,
            );
            event
        };
        assert!(!input.native_gesture_forward(CGEventType::ScrollWheel, &event(1), None));
        std::thread::sleep(Duration::from_millis(70));
        input.native_gesture_forward(CGEventType::ScrollWheel, &event(2), None);
        assert_eq!(
            input.gesture_control.ownership_guard().owner,
            gesture::Owner::Undecided,
            "native delivery timeout must not impose a minimum recognition speed"
        );
        input.gesture_control.ownership_guard().owner = gesture::Owner::Wm;
        assert!(!input.native_gesture_forward(CGEventType::ScrollWheel, &event(2), None));
    }

    #[test]
    fn horizontal_warp_geometry() {
        let rect =
            |x, y, w, h| CGRect::new(CGPoint::new(x, y), objc2_core_foundation::CGSize::new(w, h));
        let top = rect(100.0, 0.0, 100.0, 100.0);
        let middle = rect(-50.0, 100.0, 80.0, 70.0);
        let bottom = rect(300.0, 170.0, 100.0, 100.0);
        let mut screens = vec![bottom, top, middle];
        sort_warp_screens(&mut screens, Some(HorizontalMouseWarp::TopToBottom));
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(198.0, 20.0), 1),
            Some(CGPoint::new(-44.0, 120.0))
        );
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(-49.0, 120.0), -1),
            Some(CGPoint::new(194.0, 20.0))
        );
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(101.0, 20.0), -1),
            None
        );
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(398.0, 190.0), 1),
            None
        );
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(101.0, 20.0), 1),
            None
        );
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(198.0, 20.0), -1),
            None
        );
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(198.0, 90.0), 1),
            None
        );
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(-49.0, 120.0), 1),
            None
        );
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(28.0, 120.0), 1),
            Some(CGPoint::new(306.0, 190.0))
        );
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(-44.0, 120.0), -1),
            None
        );
        sort_warp_screens(&mut screens, Some(HorizontalMouseWarp::BottomToTop));
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(398.0, 190.0), 1),
            Some(CGPoint::new(-44.0, 120.0))
        );
    }

    #[test]
    fn horizontal_warp_shared_boundary_belongs_to_lower_display() {
        let top = CGRect::new(
            CGPoint::new(0.0, 0.0),
            objc2_core_foundation::CGSize::new(100.0, 900.0),
        );
        let bottom = CGRect::new(CGPoint::new(0.0, 900.0), top.size);
        assert_eq!(
            horizontal_warp_target(&[top, bottom], CGPoint::new(0.0, 900.0), -1),
            Some(CGPoint::new(94.0, 0.0))
        );
        assert_eq!(
            horizontal_warp_target(&[bottom, top], CGPoint::new(99.0, 900.0), 1),
            Some(CGPoint::new(6.0, 0.0))
        );
        assert_eq!(
            horizontal_warp_target(&[top, bottom], CGPoint::new(100.0, 900.0), -1),
            None
        );
    }

    #[test]
    fn disabled_horizontal_warp_does_not_borrow_state_or_screens() {
        let (input, _, _) = input();
        let event = CGEvent::new(None).unwrap();
        let _state = input.state.borrow_mut();
        let _screens = input.warp_screens.borrow_mut();
        assert_eq!(input.maybe_horizontal_mouse_warp(&event), None);
    }

    #[test]
    fn hid_mouse_throttle_uses_mach_ticks_instead_of_nanoseconds() {
        let (input, _, _) = input();
        // This Apple Silicon timebase is 125/3 ns per tick. Sixteen milliseconds
        // is 384,000 ticks; interpreting nanoseconds as ticks would delay FFM.
        let interval = interval_in_ticks(MOUSE_MOVE_MIN_INTERVAL_NS_NORMAL, 125, 3);
        assert_eq!(interval, 384_000);
        assert_eq!(
            interval_in_ticks(MOUSE_MOVE_MIN_INTERVAL_NS_LOW_POWER, 125, 3),
            768_000
        );
        assert_eq!(
            interval_in_ticks(MOUSE_MOVE_MIN_INTERVAL_NS_NORMAL, 1, 1),
            16_000_000
        );
        input.mouse_move_min_interval_ticks.set(interval);
        let event = CGEvent::new_mouse_event(
            None,
            CGEventType::MouseMoved,
            CGPoint::new(20.0, 30.0),
            objc2_core_graphics::CGMouseButton::Left,
        )
        .unwrap();
        let start = 1_000_000_000;
        CGEvent::set_timestamp(Some(&event), start);
        assert_eq!(input.admit_mouse_move(&event), Some(CGPoint::new(20.0, 30.0)));
        CGEvent::set_timestamp(Some(&event), start + interval - 1);
        assert!(input.admit_mouse_move(&event).is_none());
        // Moving elsewhere does not bypass the time-based sample gate.
        CGEvent::set_location(Some(&event), CGPoint::new(150.0, 30.0));
        assert!(input.admit_mouse_move(&event).is_none());
        CGEvent::set_timestamp(Some(&event), start + interval);
        assert_eq!(input.admit_mouse_move(&event), Some(CGPoint::new(150.0, 30.0)));
        // An older timestamp (e.g. switching event sources) resets the gate
        // rather than rejecting hardware input until the old clock catches up.
        CGEvent::set_timestamp(Some(&event), start - interval);
        assert!(input.admit_mouse_move(&event).is_some());
        CGEvent::set_timestamp(Some(&event), start - 1);
        assert!(input.admit_mouse_move(&event).is_none());
        CGEvent::set_timestamp(Some(&event), start);
        assert!(input.admit_mouse_move(&event).is_some());
    }

    #[test]
    fn final_throttled_mouse_motion_publishes_hover_after_pointer_stops() {
        for low_power in [false, true] {
            let (mut input, _, mut events) = input();
            let (requests_tx, requests_rx) = actor::channel();
            input.requests_rx = Some(requests_rx);
            {
                let mut state = input.state.borrow_mut();
                state.event_processing_enabled = true;
                state.focus_follows_mouse_config_enabled = true;
                state.low_power_mode = low_power;
            }
            let interval = mouse_move_sampling_profile(low_power);
            input.mouse_move_min_interval_ticks.set(interval);
            let (recovery_tx, _recovery_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut ctx = CallbackCtx { this: &input, recovery_tx };
            let event = CGEvent::new_mouse_event(
                None,
                CGEventType::MouseMoved,
                CGPoint::new(150., 30.),
                objc2_core_graphics::CGMouseButton::Left,
            )
            .unwrap();
            CGEvent::set_flags(Some(&event), CGEventFlags::empty());
            let start = event::hid_event_timestamp_now();
            let context = (&mut ctx as *mut CallbackCtx).cast();
            let pointer = core::ptr::NonNull::from(&*event);
            CGEvent::set_timestamp(Some(&event), start);
            unsafe {
                input_callback(core::ptr::null_mut(), CGEventType::MouseMoved, pointer, context);
            }
            assert!(matches!(
                events.try_recv().unwrap().1,
                Event::MouseFocusPending(_)
            ));
            input.mouse_focus_publisher.discard_through(0);
            CGEvent::set_location(Some(&event), CGPoint::new(20., 30.));
            CGEvent::set_timestamp(Some(&event), start + interval / 4);
            unsafe {
                input_callback(core::ptr::null_mut(), CGEventType::MouseMoved, pointer, context);
            }
            assert!(events.try_recv().is_err(), "crossing must remain rate limited");
            crate::sys::executor::Executor::run(async move {
                let timeout = Timer::sleep(Duration::from_millis(150));
                tokio::select! {
                    _ = input.run() => panic!("input actor stopped before delivering trailing motion"),
                    _ = async {
                        loop {
                            if matches!(events.recv().await.unwrap().1, Event::MouseFocusPending(_)) {
                                break;
                            }
                        }
                    } => {}
                    _ = timeout => panic!("final motion was lost after pointer stopped; low_power={low_power}"),
                }
                drop(requests_tx);
            });
        }
    }

    #[test]
    fn deferred_hover_keeps_only_the_latest_motion_and_one_wake() {
        let (input, _, mut events) = input();
        {
            let mut state = input.state.borrow_mut();
            state.event_processing_enabled = true;
            state.focus_follows_mouse_config_enabled = true;
        }
        let (recovery_tx, mut recovery_rx) = tokio::sync::mpsc::unbounded_channel();
        input.defer_hover(10, &recovery_tx);
        let deadline = input.deferred_hover.get().unwrap().deadline;
        input.defer_hover(20, &recovery_tx);
        assert_eq!(input.deferred_hover.get().unwrap().deadline, deadline);
        assert!(matches!(
            recovery_rx.try_recv().unwrap(),
            Recovery::HoverDeferred
        ));
        assert!(recovery_rx.try_recv().is_err());
        input.mouse_focus_publisher.discard_through(10);
        input.flush_deferred_hover();
        assert!(
            matches!(events.try_recv().unwrap().1, Event::MouseFocusPending(_)),
            "the final timestamp must survive the cutoff for earlier motion"
        );
        input.flush_deferred_hover();
        assert!(
            events.try_recv().is_err(),
            "trailing motion must publish only once"
        );
    }

    #[test]
    fn newer_sample_and_focus_changes_cancel_deferred_hover() {
        let point = CGPoint::new(25., 35.);
        let requests = [
            Request::Warp(point),
            Request::WarpRelative {
                from: None,
                to: CGRect::new(point, objc2_core_foundation::CGSize::new(100., 100.)),
            },
            Request::FocusPointer(FocusPointer {
                window: None,
                visible: CGRect::ZERO,
                retain: CGRect::ZERO,
            }),
            Request::SetFocusFollowsMouseEnabled(false),
            Request::SetEventProcessing(false),
            Request::SetMissionControlActive(true, vec![]),
            Request::SetLowPowerMode(true),
            Request::ConfigUpdated(Config::default()),
        ];
        window_server::set_cursor_location_override(Some(point));
        for request in requests {
            let (input, _, mut events) = input();
            {
                let mut state = input.state.borrow_mut();
                state.event_processing_enabled = true;
                state.focus_follows_mouse_config_enabled = true;
            }
            let (recovery_tx, _) = tokio::sync::mpsc::unbounded_channel();
            input.defer_hover(event::hid_event_timestamp_now(), &recovery_tx);
            input.on_request(request, &recovery_tx);
            {
                let mut state = input.state.borrow_mut();
                state.event_processing_enabled = true;
                state.focus_follows_mouse_config_enabled = true;
                state.focus_follows_mouse_enabled = true;
            }
            input.mission_control_active.set(false);
            input.flush_deferred_hover();
            while let Ok((_, event)) = events.try_recv() {
                assert!(
                    !matches!(event, Event::MouseFocusPending(_)),
                    "re-enabling hover must require fresh pointer movement"
                );
            }
        }
        window_server::set_cursor_location_override(None);

        let (input, _, mut events) = input();
        {
            let mut state = input.state.borrow_mut();
            state.event_processing_enabled = true;
            state.focus_follows_mouse_config_enabled = true;
        }
        let (recovery_tx, _) = tokio::sync::mpsc::unbounded_channel();
        input.defer_hover(10, &recovery_tx);
        let event = CGEvent::new(None).unwrap();
        CGEvent::set_timestamp(Some(&event), 20);
        assert!(input.admit_mouse_move(&event).is_some());
        input.flush_deferred_hover();
        assert!(
            events.try_recv().is_err(),
            "fresh accepted movement supersedes deferred motion"
        );
    }

    #[test]
    fn deferred_hover_respects_modifiers_and_drag_at_arrival_and_delivery() {
        for suppressed_at_arrival in [false, true] {
            for dragging in [false, true] {
                let (input, _, mut events) = input();
                {
                    let mut state = input.state.borrow_mut();
                    state.event_processing_enabled = true;
                    state.focus_follows_mouse_config_enabled = true;
                }
                let suppress = |active: bool| {
                    let mut state = input.state.borrow_mut();
                    if dragging {
                        state.captured_button =
                            active.then_some(crate::actor::drag::MouseButton::Left);
                    } else {
                        state.disable_hotkey_active = active;
                    }
                };
                suppress(suppressed_at_arrival);
                let (recovery_tx, _) = tokio::sync::mpsc::unbounded_channel();
                input.defer_hover(10, &recovery_tx);
                suppress(!suppressed_at_arrival);
                input.flush_deferred_hover();
                assert!(events.try_recv().is_err());
            }
        }
    }

    #[test]
    fn overview_passes_sampled_and_skipped_mouse_motion_to_cursor() {
        let (input, mut wm_rx, mut native_rx) = input();
        let (tx, mut rx) = actor::channel();
        *input.mission_control_tx.borrow_mut() = Some(tx);
        input.mission_control_active.set(true);
        input.mouse_move_min_interval_ticks.set(100);
        let (recovery_tx, _) = tokio::sync::mpsc::unbounded_channel();
        let mut ctx = CallbackCtx { this: &input, recovery_tx };
        let event = CGEvent::new(None).unwrap();
        CGEvent::set_type(Some(&event), CGEventType::MouseMoved);
        CGEvent::set_timestamp(Some(&event), 1000);
        CGEvent::set_location(Some(&event), CGPoint::new(30.0, 40.0));
        let event_ptr = core::ptr::NonNull::from(&*event);
        let context = (&mut ctx as *mut CallbackCtx).cast();
        let result = unsafe {
            input_callback(
                core::ptr::null_mut(),
                CGEventType::MouseMoved,
                event_ptr,
                context,
            )
        };
        assert_eq!(result, event_ptr.as_ptr());
        assert!(matches!(
            rx.try_recv().unwrap().1,
            super::super::mission_control::Event::Input(
                super::super::mission_control::Input::Move(_)
            )
        ));
        CGEvent::set_timestamp(Some(&event), 1001);
        let result = unsafe {
            input_callback(
                core::ptr::null_mut(),
                CGEventType::MouseMoved,
                event_ptr,
                context,
            )
        };
        assert_eq!(result, event_ptr.as_ptr());
        assert!(rx.try_recv().is_err());
        assert!(wm_rx.try_recv().is_err());
        assert!(native_rx.try_recv().is_err());
    }

    #[test]
    fn overview_pointer_sequence_never_enters_native_drag_path() {
        let (input, mut wm_rx, mut native_rx) = input();
        let (tx, mut rx) = actor::channel();
        *input.mission_control_tx.borrow_mut() = Some(tx);
        input.mission_control_active.set(true);
        let event = CGEvent::new(None).unwrap();
        CGEvent::set_location(Some(&event), CGPoint::new(30.0, 40.0));
        for ty in [
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseDragged,
            CGEventType::LeftMouseUp,
        ] {
            assert_eq!(
                input.on_event(ty, &event, None),
                ty == CGEventType::LeftMouseDragged
            );
            if ty == CGEventType::LeftMouseDragged {
                assert_eq!(CGEvent::r#type(Some(&event)), CGEventType::MouseMoved);
            }
        }
        assert!(matches!(
            rx.try_recv().unwrap().1,
            super::super::mission_control::Event::Input(
                super::super::mission_control::Input::PointerDown(_)
            )
        ));
        assert!(matches!(
            rx.try_recv().unwrap().1,
            super::super::mission_control::Event::Input(
                super::super::mission_control::Input::PointerDrag(_)
            )
        ));
        assert!(matches!(
            rx.try_recv().unwrap().1,
            super::super::mission_control::Event::Input(
                super::super::mission_control::Input::PointerUp(_)
            )
        ));
        assert!(rx.try_recv().is_err());
        assert!(native_rx.try_recv().is_err());
        assert!(wm_rx.try_recv().is_err());
    }

    #[test]
    fn overview_right_drag_pans_without_native_drag() {
        let (input, mut wm_rx, mut native_rx) = input();
        let (tx, mut rx) = actor::channel();
        *input.mission_control_tx.borrow_mut() = Some(tx);
        input.mission_control_active.set(true);
        let event = CGEvent::new_mouse_event(
            None,
            CGEventType::RightMouseDragged,
            CGPoint::new(30.0, 40.0),
            objc2_core_graphics::CGMouseButton::Right,
        )
        .unwrap();
        CGEvent::set_location(Some(&event), CGPoint::new(30.0, 40.0));
        CGEvent::set_integer_value_field(Some(&event), CGEventField::MouseEventDeltaX, 25);
        for ty in [
            CGEventType::RightMouseDown,
            CGEventType::RightMouseDragged,
            CGEventType::RightMouseUp,
        ] {
            if ty != CGEventType::RightMouseDown {
                CGEvent::set_location(Some(&event), CGPoint::new(1200., 40.));
            }
            assert_eq!(
                input.on_event(ty, &event, None),
                ty == CGEventType::RightMouseDragged
            );
            if ty == CGEventType::RightMouseDragged {
                assert_eq!(CGEvent::r#type(Some(&event)), CGEventType::MouseMoved);
            }
        }
        use super::super::mission_control::{Event as OverviewEvent, Input as OverviewInput};
        for expected in [0, 1, 2] {
            let OverviewEvent::Input(input) = rx.try_recv().unwrap().1 else {
                panic!("pan input");
            };
            let point = match (expected, input) {
                (0, OverviewInput::BeginPan(p))
                | (1, OverviewInput::Pan(p))
                | (2, OverviewInput::EndPan(p)) => p,
                other => panic!("pan lost its native phase: {other:?}"),
            };
            // Native pointer position, rather than the unrelated raw device delta.
            assert_eq!(point, CGPoint::new(if expected == 0 { 30. } else { 1200. }, 40.));
        }
        // Releasing outside the host ends capture; subsequent scrolling belongs to that desktop.
        assert!(input.on_event(CGEventType::ScrollWheel, &event, None));
        assert!(rx.try_recv().is_err());
        assert!(native_rx.try_recv().is_err());
        assert!(wm_rx.try_recv().is_err());
    }

    #[test]
    fn shift_wheel_pans_strip_without_changing_workspace_axis() {
        let (input, _, _) = input();
        let (tx, mut rx) = actor::channel();
        *input.mission_control_tx.borrow_mut() = Some(tx);
        input.mission_control_active.set(true);
        let event = CGEvent::new_scroll_wheel_event2(
            None,
            objc2_core_graphics::CGScrollEventUnit::Pixel,
            2,
            -60,
            0,
            0,
        )
        .unwrap();
        CGEvent::set_location(Some(&event), CGPoint::new(30., 40.));
        CGEvent::set_flags(Some(&event), CGEventFlags::MaskShift);
        assert!(!input.on_event(CGEventType::ScrollWheel, &event, None));
        assert!(
            matches!(rx.try_recv().unwrap().1, super::super::mission_control::Event::Input(super::super::mission_control::Input::Scroll { delta, .. }) if delta == CGPoint::new(-60.0, 0.0))
        );
        assert_eq!(
            overview_scroll_delta(CGPoint::new(-30.0, 0.0), CGEventFlags::MaskShift),
            CGPoint::new(-30.0, 0.0)
        );
        assert_eq!(
            overview_scroll_delta(CGPoint::new(0.0, -60.0), CGEventFlags::empty()),
            CGPoint::new(0.0, -60.0)
        );
    }

    #[test]
    fn overview_consumes_scroll_and_routes_point_deltas() {
        let (input, _, _) = input();
        let (tx, mut rx) = actor::channel();
        *input.mission_control_tx.borrow_mut() = Some(tx);
        input.mission_control_active.set(true);
        let event = CGEvent::new_scroll_wheel_event2(
            None,
            objc2_core_graphics::CGScrollEventUnit::Pixel,
            2,
            -60,
            12,
            0,
        )
        .unwrap();
        CGEvent::set_location(Some(&event), CGPoint::new(30.0, 40.0));
        assert!(!input.on_event(CGEventType::ScrollWheel, &event, None));
        let (
            _,
            super::super::mission_control::Event::Input(
                super::super::mission_control::Input::Scroll { point, delta },
            ),
        ) = rx.try_recv().unwrap()
        else {
            panic!("expected Overview scroll")
        };
        assert_eq!(point, CGPoint::new(30.0, 40.0));
        assert_eq!(delta, CGPoint::new(12.0, -60.0));
        for flags in [CGEventFlags::MaskCommand, CGEventFlags::MaskControl] {
            CGEvent::set_flags(Some(&event), flags);
            assert!(!input.on_event(CGEventType::ScrollWheel, &event, None));
            assert!(
                matches!(rx.try_recv().unwrap().1,super::super::mission_control::Event::Input(super::super::mission_control::Input::Zoom{point,delta}) if point==CGPoint::new(30.,40.) && delta==CGPoint::new(12.,-60.))
            );
        }
        CGEvent::set_flags(Some(&event), CGEventFlags::empty());
        input.mission_control_active.set(false);
        assert!(input.on_event(CGEventType::ScrollWheel, &event, None));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn absent_overview_sender_safely_ignores_commands() {
        let (input, _, _) = input();
        input.mission_control_tx.borrow_mut().take();
        input.send_overview(super::super::mission_control::Event::ShowAll);
        assert!(!input.mission_control_active.get());
    }

    #[test]
    fn input_runs_on_cf_run_loop_without_a_tokio_runtime() {
        let (input, _, _) = input();
        // The closed request channel makes the actor exit after polling select.
        // Even disabled select branches used to construct a Tokio sleep here.
        crate::sys::executor::Executor::run(input.run());
    }

    fn input() -> (Input, actor::Receiver<WmEvent>, actor::Receiver<Event>) {
        let (events_tx, events_rx) = actor::channel();
        let (_, requests_rx) = actor::channel();
        let (wm_tx, wm_rx) = actor::channel();
        let (mc_tx, _) = actor::channel();
        let mut config = Config::default();
        config.settings.gestures.enabled = false;
        config.settings.layout.scrolling.gestures.enabled = false;
        config.settings.focus_follows_mouse = false;
        config.settings.focus_follows_mouse_disable_hotkey = None;
        config.settings.mouse_hides_on_focus = false;
        config.settings.mouse_follows_focus = false;
        let input = Input::new(
            config,
            events_tx,
            requests_rx,
            wm_tx,
            Some(mc_tx),
            Arc::default(),
        );
        input.mission_control_bounds.borrow_mut().push(CGRect::new(
            CGPoint::ZERO,
            objc2_core_foundation::CGSize::new(1000., 1000.),
        ));
        (input, wm_rx, events_rx)
    }

    #[test]
    fn queued_modifier_drag_moves_the_window_under_the_initial_press() {
        use objc2_core_foundation::CGSize;
        use objc2_core_graphics::CGMouseButton;

        use crate::actor::app::WindowId;
        use crate::actor::drag::DragMotion;
        use crate::actor::reactor::testing::{make_windows, test_context};

        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
        apps.make_app_and_settle_on_screen(
            &mut reactor,
            screen,
            SpaceId::new(1),
            1,
            make_windows(2),
        );
        let source = WindowId::new(1, 1);
        let neighbor = WindowId::new(1, 2);
        let initial = apps.windows[&source].frame;
        let untouched = apps.windows[&neighbor].frame;
        let point = untouched.mid();
        let (input, _, mut events) = input();
        let press = CGEvent::new_mouse_event(
            None,
            CGEventType::LeftMouseDown,
            initial.mid(),
            CGMouseButton::Left,
        )
        .unwrap();
        CGEvent::set_flags(Some(&press), CGEventFlags::MaskSecondaryFn);
        window_server::set_window_at_point_regions(Some(vec![
            (initial, reactor.test_window_server_id(source)),
            (untouched, reactor.test_window_server_id(neighbor)),
        ]));
        window_server::set_cursor_location_override(Some(point));
        assert!(!input.on_event(CGEventType::LeftMouseDown, &press, None));
        window_server::set_window_at_point_regions(Some(vec![]));
        reactor.handle_events(vec![
            events.try_recv().unwrap().1,
            Event::DragMotion(DragMotion { point }),
        ]);
        window_server::set_cursor_location_override(None);
        window_server::set_window_at_point_regions(None);
        apps.simulate_events();
        assert_eq!(apps.windows[&source].frame.mid(), point);
        assert_eq!(apps.windows[&neighbor].frame, untouched);
    }

    #[test]
    fn pointer_focus_intent_captures_click_before_window_is_raised() {
        let (input, _, mut events) = input();
        {
            let mut state = input.state.borrow_mut();
            state.event_processing_enabled = true;
            state.mouse_follows_focus = true;
            state.mouse_features_enabled = false;
        }
        let mask = input.desired_event_mask();
        for event_type in [
            CGEventType::LeftMouseDown,
            CGEventType::RightMouseDown,
            CGEventType::KeyDown,
            CGEventType::FlagsChanged,
        ] {
            assert_ne!(
                mask & (1u64 << event_type.0),
                0,
                "must observe focus input {event_type:?}"
            );
        }
        let source = window_server::WindowServerId::new(41);
        let target = window_server::WindowServerId::new(42);
        let event = CGEvent::new(None).unwrap();
        for event_type in [CGEventType::LeftMouseDown, CGEventType::RightMouseDown] {
            window_server::set_window_under_cursor_override(Some(Some(source)));
            assert!(input.on_event(event_type, &event, None));
            window_server::set_window_under_cursor_override(Some(Some(target)));
            assert!(
                matches!(events.try_recv().unwrap().1, Event::PointerFocusIntent(Some(window), _) if window == source)
            );
        }
        window_server::set_window_under_cursor_override(None);
        let event = CGEvent::new_keyboard_event(None, 0x3f, true).unwrap();
        CGEvent::set_flags(Some(&event), CGEventFlags::MaskSecondaryFn);
        for event_type in [CGEventType::KeyDown, CGEventType::FlagsChanged] {
            input.on_event(event_type, &event, None);
            if event_type == CGEventType::KeyDown {
                assert!(matches!(events.try_recv().unwrap().1, Event::KeyboardInput));
            }
            assert!(
                matches!(events.try_recv().unwrap().1, Event::PointerFocusIntent(None, _)),
                "keyboard must clear stale click intent"
            );
        }
        CGEvent::set_flags(Some(&event), CGEventFlags::empty());
        input.on_event(CGEventType::FlagsChanged, &event, None);
        assert!(
            events.try_recv().is_err(),
            "releasing a drag modifier must preserve drop intent"
        );
    }

    #[test]
    fn focus_warp_rejects_pre_warp_hid_motion() {
        for relative in [false, true] {
            let (input, _, mut events) = input();
            {
                let mut state = input.state.borrow_mut();
                state.event_processing_enabled = true;
                state.focus_follows_mouse_config_enabled = true;
            }
            let point = CGPoint::new(25., 35.);
            window_server::set_cursor_location_override(Some(point));
            let request = if relative {
                Request::WarpRelative {
                    from: None,
                    to: CGRect::new(point, objc2_core_foundation::CGSize::ZERO),
                }
            } else {
                Request::Warp(point)
            };
            let (recovery_tx, _) = tokio::sync::mpsc::unbounded_channel();
            input.on_request(request, &recovery_tx);
            let motion = CGEvent::new(None).unwrap();
            CGEvent::set_timestamp(Some(&motion), 1);
            input.on_event(CGEventType::MouseMoved, &motion, None);
            assert!(
                events.try_recv().is_err(),
                "relative={relative}: stale motion must not request focus"
            );
            CGEvent::set_timestamp(Some(&motion), event::hid_event_timestamp_now());
            input.on_event(CGEventType::MouseMoved, &motion, None);
            assert!(
                matches!(events.try_recv().unwrap().1, Event::MouseFocusPending(_)),
                "relative={relative}: first post-warp motion must resume focus following"
            );
            window_server::set_cursor_location_override(None);
        }
    }

    #[test]
    fn opening_overview_cancels_the_native_press_before_taking_mouse_up() {
        let (input, _, mut events) = input();
        input.state.borrow_mut().native_press_screen = Some(CGRect::ZERO);
        let (recovery, _) = tokio::sync::mpsc::unbounded_channel();
        input.on_request(Request::SetMissionControlActive(true, vec![]), &recovery);
        input.on_request(Request::SetMissionControlActive(true, vec![]), &recovery);
        let cancellations = std::iter::from_fn(|| events.try_recv().ok())
            .filter(|(_, event)| matches!(event, Event::DragCancel))
            .count();
        assert_eq!(cancellations, 1);
    }

    #[test]
    fn mask_tracks_mouse_feature_enablement() {
        let (input, _, _) = input();
        let keyboard_mask = 1u64 << CGEventType::KeyDown.0;
        assert_eq!(input.desired_event_mask(), keyboard_mask);
        input.state.borrow_mut().mouse_features_enabled = false;
        input.state.borrow_mut().event_processing_enabled = true;
        let stable_release_mask =
            (1u64 << CGEventType::LeftMouseUp.0) | (1u64 << CGEventType::RightMouseUp.0);
        assert_eq!(input.desired_event_mask(), stable_release_mask | keyboard_mask);
        input.state.borrow_mut().focus_follows_mouse_config_enabled = true;
        assert_eq!(
            input.desired_event_mask(),
            stable_release_mask | keyboard_mask | (1u64 << CGEventType::MouseMoved.0)
        );
        input.state.borrow_mut().mouse_settings.action2 = MouseAction::Move;
        input.state.borrow_mut().mouse_features_enabled = true;
        let mouse_mask = input.desired_event_mask();
        assert_ne!(mouse_mask & (1u64 << CGEventType::LeftMouseDown.0), 0);
        assert_ne!(mouse_mask & (1u64 << CGEventType::RightMouseDown.0), 0);
        assert_ne!(mouse_mask & (1u64 << CGEventType::LeftMouseDragged.0), 0);
        assert_ne!(mouse_mask & (1u64 << CGEventType::RightMouseDragged.0), 0);
        input.state.borrow_mut().mouse_settings.action2 = MouseAction::None;
        let left_only_mask = input.desired_event_mask();
        assert_ne!(left_only_mask & (1u64 << CGEventType::LeftMouseDown.0), 0);
        assert_eq!(left_only_mask & (1u64 << CGEventType::RightMouseDown.0), 0);
        assert_eq!(left_only_mask & (1u64 << CGEventType::RightMouseDragged.0), 0);
        input.state.borrow_mut().focus_follows_mouse_config_enabled = false;
        input.state.borrow_mut().mouse_features_enabled = false;
        input.mission_control_active.set(true);
        let mask = input.desired_event_mask();
        assert_ne!(mask & (1u64 << CGEventType::ScrollWheel.0), 0);
        assert_ne!(mask & (1u64 << CGEventType::KeyDown.0), 0);
        assert_eq!(mask & (1u64 << CGEventType::KeyUp.0), 0);
        assert_ne!(mask & (1u64 << CGEventType::RightMouseDown.0), 0);
        assert_ne!(mask & (1u64 << CGEventType::LeftMouseDragged.0), 0);
        input.mission_control_active.set(false);
        *input.disable_hotkey.borrow_mut() = Some(Hotkey::new(Modifiers::empty(), KeyCode::KeyA));
        assert_ne!(input.desired_event_mask() & (1u64 << CGEventType::KeyUp.0), 0);
        *input.disable_hotkey.borrow_mut() =
            Some(Hotkey::new(Modifiers::empty(), KeyCode::ShiftLeft));
        assert_eq!(input.desired_event_mask() & (1u64 << CGEventType::KeyUp.0), 0);
    }

    #[test]
    fn hotkey_maps_are_deferred_until_app_events_are_registered() {
        std::thread::spawn(|| {
            let (input, _, _) = input();
            assert!(!input.bindings.borrow().has_hotkeys());
            let (recovery, _) = tokio::sync::mpsc::unbounded_channel();
            input.on_request(Request::KeyboardLayoutChanged, &recovery);
            assert!(!input.bindings.borrow().has_hotkeys());
            input.on_request(Request::EnableHotkeys, &recovery);
            let key_mask = (1u64 << CGEventType::KeyDown.0) | (1u64 << CGEventType::FlagsChanged.0);
            assert_eq!(input.desired_event_mask() & key_mask, key_mask);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn overview_hotkey_release_activates_once_after_all_keys_and_open_acknowledgement() {
        use super::super::mission_control::{Event as OverviewEvent, Input as OverviewInput};
        for enabled in [false, true] {
            for release_before_open in [false, true] {
                for modifiers_first in [false, true] {
                    for modified in [false, true] {
                        let mut config = Config::default();
                        config.settings.ui.mission_control.activate_on_hotkey_release = enabled;
                        config.settings.gestures.enabled = false;
                        config.settings.layout.scrolling.gestures.enabled = false;
                        config.settings.focus_follows_mouse = false;
                        config.settings.focus_follows_mouse_disable_hotkey = None;
                        config.settings.mouse_hides_on_focus = false;
                        let (events, _) = actor::channel();
                        let (_, requests) = actor::channel();
                        let (wm, mut wm_rx) = actor::channel();
                        let (overview, mut overview_rx) = actor::channel();
                        config.binding_mode_specs = vec![("default".into(), vec![(
                            if modified {
                                "Alt + Ctrl + A".into()
                            } else {
                                "A".into()
                            },
                            WmCommand::Wm(wm_controller::WmCmd::ShowMissionControlAll),
                        )])];
                        let input = Input::new(
                            config,
                            events,
                            requests,
                            wm,
                            Some(overview),
                            Arc::default(),
                        );
                        input.bindings.borrow_mut().enable();
                        assert_eq!(
                            input.desired_event_mask() & (1u64 << CGEventType::KeyUp.0) != 0,
                            enabled
                        );
                        let flags = if modified {
                            CGEventFlags::MaskAlternate | CGEventFlags::MaskControl
                        } else {
                            CGEventFlags::empty()
                        };
                        let key = CGEvent::new_keyboard_event(None, 0, true).unwrap();
                        CGEvent::set_flags(Some(&key), flags);
                        assert!(!input.on_event(CGEventType::KeyDown, &key, None));
                        assert!(matches!(
                            wm_rx.try_recv().unwrap().1,
                            WmEvent::Command(WmCommand::Wm(
                                wm_controller::WmCmd::ShowMissionControlAll
                            ))
                        ));
                        assert!(overview_rx.try_recv().is_err());
                        let (recovery, _) = tokio::sync::mpsc::unbounded_channel();
                        if !release_before_open {
                            input.on_request(
                                Request::SetMissionControlActive(true, Vec::new()),
                                &recovery,
                            );
                        }
                        // Caps Lock is not a held modifier and must not prevent activation.
                        let caps = CGEventFlags::MaskAlphaShift;
                        let modifier = CGEvent::new_keyboard_event(None, 58, false).unwrap();
                        if modified && modifiers_first {
                            CGEvent::set_flags(Some(&modifier), CGEventFlags::MaskControl | caps);
                            input.on_event(CGEventType::FlagsChanged, &modifier, None);
                            assert!(overview_rx.try_recv().is_err());
                            CGEvent::set_flags(Some(&modifier), caps);
                            input.on_event(CGEventType::FlagsChanged, &modifier, None);
                            assert!(overview_rx.try_recv().is_err());
                        }
                        CGEvent::set_flags(
                            Some(&key),
                            if modified && !modifiers_first {
                                flags | caps
                            } else {
                                caps
                            },
                        );
                        input.on_event(CGEventType::KeyUp, &key, None);
                        if modified && !modifiers_first {
                            assert!(overview_rx.try_recv().is_err());
                            CGEvent::set_flags(Some(&modifier), CGEventFlags::MaskControl | caps);
                            input.on_event(CGEventType::FlagsChanged, &modifier, None);
                            assert!(overview_rx.try_recv().is_err());
                            CGEvent::set_flags(Some(&modifier), caps);
                            input.on_event(CGEventType::FlagsChanged, &modifier, None);
                        }
                        if release_before_open {
                            assert!(overview_rx.try_recv().is_err());
                            input.on_request(
                                Request::SetMissionControlActive(true, Vec::new()),
                                &recovery,
                            );
                        }
                        if enabled {
                            assert!(matches!(
                                overview_rx
                                    .try_recv()
                                    .expect("released overview hotkey must activate its selection")
                                    .1,
                                OverviewEvent::Input(OverviewInput::Activate)
                            ));
                        }
                        assert!(overview_rx.try_recv().is_err());
                        input.on_event(CGEventType::KeyUp, &key, None);
                        input.on_event(CGEventType::FlagsChanged, &modifier, None);
                        assert!(
                            overview_rx.try_recv().is_err(),
                            "activation must happen at most once"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn configured_overview_actions_use_selected_mode_without_desktop_dispatch() {
        use super::super::mission_control::{Event as OverviewEvent, Input as OverviewInput};
        use crate::common::config::WorkspaceSelector;
        use crate::layout_engine::{Direction, LayoutCommand};
        let commands = [
            WmCommand::ReactorCommand(super::super::reactor::Command::Layout(
                LayoutCommand::MoveFocus(Direction::Left),
            )),
            WmCommand::ReactorCommand(super::super::reactor::Command::Layout(
                LayoutCommand::MoveNode(Direction::Right),
            )),
            WmCommand::Wm(wm_controller::WmCmd::MoveWindowToWorkspace(
                WorkspaceSelector::Index(1),
            )),
            WmCommand::Wm(wm_controller::WmCmd::SwitchToWorkspace(
                WorkspaceSelector::Index(1),
            )),
        ];
        for (index, command) in commands.into_iter().enumerate() {
            let (input, mut wm_rx, mut events_rx) = input();
            let (overview, mut rx) = actor::channel();
            *input.mission_control_tx.borrow_mut() = Some(overview);
            input.mission_control_active.set(true);
            input.update_binding_specs(vec![
                ("default".into(), vec![]),
                ("overview".into(), vec![("Alt + A".into(), command)]),
            ]);
            input.bindings.borrow_mut().enable();
            input.transition_binding_mode("overview");
            assert!(
                matches!(events_rx.try_recv().unwrap().1, Event::BindingModeChanged { mode } if mode == "overview")
            );
            let key = CGEvent::new_keyboard_event(None, 0, true).unwrap();
            CGEvent::set_flags(Some(&key), CGEventFlags::MaskAlternate);
            assert!(!input.on_event(CGEventType::KeyDown, &key, None));
            match (index, rx.try_recv().unwrap().1) {
                (0, OverviewEvent::Input(OverviewInput::Left))
                | (1, OverviewEvent::Input(OverviewInput::MoveNode(Direction::Right)))
                | (
                    2,
                    OverviewEvent::Input(OverviewInput::MoveToWorkspace(
                        WorkspaceSelector::Index(1),
                        false,
                    )),
                )
                | (
                    3,
                    OverviewEvent::Input(OverviewInput::SwitchWorkspace(WorkspaceSelector::Index(
                        1,
                    ))),
                ) => {}
                unexpected => panic!("unexpected overview action: {unexpected:?}"),
            }
            assert!(wm_rx.try_recv().is_err());
            assert!(matches!(events_rx.try_recv().unwrap().1, Event::KeyboardInput));
            assert!(events_rx.try_recv().is_err());
        }
    }

    #[test]
    fn explicit_overview_actions_cancel_pending_hotkey_release_activation() {
        use super::super::mission_control::{Event as OverviewEvent, Input as OverviewInput};
        for (code, activate) in [(53, false), (36, true)] {
            let (input, _, _) = input();
            let (overview, mut rx) = actor::channel();
            *input.mission_control_tx.borrow_mut() = Some(overview);
            input.activate_on_hotkey_release.set(true);
            input.update_binding_specs(vec![("default".into(), vec![(
                "Alt + A".into(),
                WmCommand::Wm(wm_controller::WmCmd::ShowMissionControlAll),
            )])]);
            input.bindings.borrow_mut().enable();
            let key = CGEvent::new_keyboard_event(None, 0, true).unwrap();
            CGEvent::set_flags(Some(&key), CGEventFlags::MaskAlternate);
            input.on_event(CGEventType::KeyDown, &key, None);
            input.mission_control_active.set(true);
            let action = CGEvent::new_keyboard_event(None, code, true).unwrap();
            CGEvent::set_flags(Some(&action), CGEventFlags::empty());
            input.on_event(CGEventType::KeyDown, &action, None);
            match rx.try_recv().unwrap().1 {
                OverviewEvent::Input(OverviewInput::Activate) => assert!(activate),
                OverviewEvent::Input(OverviewInput::Dismiss) => assert!(!activate),
                unexpected => panic!("unexpected overview action: {unexpected:?}"),
            }
            CGEvent::set_flags(Some(&key), CGEventFlags::empty());
            input.on_event(CGEventType::KeyUp, &key, None);
            assert!(
                rx.try_recv().is_err(),
                "releasing a cancelled opener must not activate again"
            );
        }
    }

    #[test]
    fn unbound_keyboard_input_releases_lifecycle_guard_without_consuming_keys() {
        let (input, mut wm_rx, mut events_rx) = input();
        assert_ne!(input.desired_event_mask() & (1u64 << CGEventType::KeyDown.0), 0);
        let event = CGEvent::new_keyboard_event(None, 0, true).unwrap();
        CGEvent::set_flags(Some(&event), CGEventFlags::empty());
        assert!(input.on_event(CGEventType::KeyDown, &event, None));
        assert!(matches!(events_rx.try_recv().unwrap().1, Event::KeyboardInput));
        assert!(events_rx.try_recv().is_err());
        assert!(wm_rx.try_recv().is_err());

        // Releases and Wm's own posted keys cannot release the wake guard.
        assert!(input.on_event(CGEventType::KeyUp, &event, None));
        CGEvent::set_integer_value_field(
            Some(&event),
            CGEventField::EventSourceUserData,
            0x5249_4654,
        );
        assert!(input.on_event(CGEventType::KeyDown, &event, None));
        assert!(events_rx.try_recv().is_err());
        assert!(wm_rx.try_recv().is_err());
    }

    #[test]
    fn hotkeys_suppress_repeats_but_do_not_intercept_wm_synthetic_keys() {
        let (input, mut wm_rx, _) = input();
        input.update_binding_specs(vec![("default".into(), vec![(
            "A".into(),
            WmCommand::Wm(wm_controller::WmCmd::ReloadConfig),
        )])]);
        input.bindings.borrow_mut().enable();
        let event = CGEvent::new_keyboard_event(None, 0, true).unwrap();
        CGEvent::set_flags(Some(&event), CGEventFlags::empty());
        assert!(!input.on_event(CGEventType::KeyDown, &event, None));
        assert!(wm_rx.try_recv().unwrap().0.is_none());
        CGEvent::set_integer_value_field(Some(&event), CGEventField::KeyboardEventAutorepeat, 1);
        assert!(!input.on_event(CGEventType::KeyDown, &event, None));
        assert!(wm_rx.try_recv().is_err());
        CGEvent::set_integer_value_field(
            Some(&event),
            CGEventField::EventSourceUserData,
            0x5249_4654,
        );
        assert!(input.on_event(CGEventType::KeyDown, &event, None));
        assert!(wm_rx.try_recv().is_err());
    }

    #[test]
    fn binding_mode_survives_layout_and_unrelated_config_updates_until_bindings_change() {
        let (input, mut wm, mut events) = input();
        let (recovery, _) = tokio::sync::mpsc::unbounded_channel();
        let mut mode_changes = || {
            std::iter::from_fn(|| events.try_recv().ok())
                .filter_map(|(_, event)| match event {
                    Event::BindingModeChanged { mode } => Some(mode),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let mut config =
            Config::parse("[settings]\n[keys]\n[binding_modes.alpha]\nA = \"reload_config\"")
                .unwrap();
        input.on_request(Request::ConfigUpdated(config.clone()), &recovery);
        input.on_request(Request::EnableHotkeys, &recovery);
        input.on_request(Request::SetBindingMode("alpha".into()), &recovery);
        assert_eq!(mode_changes(), ["alpha"]);
        input.on_request(Request::SetBindingMode("alpha".into()), &recovery);
        input.on_request(Request::SetBindingMode("missing".into()), &recovery);
        config.settings.animate = !config.settings.animate;
        input.on_request(Request::ConfigUpdated(config.clone()), &recovery);
        input.on_request(Request::KeyboardLayoutChanged, &recovery);
        assert!(mode_changes().is_empty());
        let a = CGEvent::new_keyboard_event(None, 0, true).unwrap();
        CGEvent::set_flags(Some(&a), CGEventFlags::empty());
        assert!(!input.on_event(CGEventType::KeyDown, &a, None));
        assert!(matches!(
            wm.try_recv().unwrap().1,
            WmEvent::Command(WmCommand::Wm(wm_controller::WmCmd::ReloadConfig))
        ));
        config.binding_mode_specs[1].1.clear();
        input.on_request(Request::ConfigUpdated(config), &recovery);
        assert_eq!(mode_changes(), ["default"]);
        assert!(input.on_event(CGEventType::KeyDown, &a, None));
        assert!(wm.try_recv().is_err());
    }

    #[test]
    fn active_mode_replacement_unbinds_default_keys_and_mode_switches_are_immediate() {
        let (input, mut wm_rx, _) = input();
        let config = Config::parse(
            r#"
                [settings]
                [keys]
                "A" = "reload_config"
                "B" = { binding_mode = "resize" }
                [binding_modes.resize]
                "Escape" = { binding_mode = "default" }
            "#,
        )
        .unwrap();
        input.update_binding_specs(config.binding_mode_specs);
        input.bindings.borrow_mut().enable();

        let b = CGEvent::new_keyboard_event(None, 11, true).unwrap();
        CGEvent::set_flags(Some(&b), CGEventFlags::empty());
        assert!(!input.on_event(CGEventType::KeyDown, &b, None));
        assert_eq!(input.bindings.borrow().active_name(), "resize");

        let a = CGEvent::new_keyboard_event(None, 0, true).unwrap();
        CGEvent::set_flags(Some(&a), CGEventFlags::empty());
        assert!(input.on_event(CGEventType::KeyDown, &a, None));
        assert!(wm_rx.try_recv().is_err());

        CGEvent::set_integer_value_field(Some(&b), CGEventField::KeyboardEventAutorepeat, 1);
        assert!(input.on_event(CGEventType::KeyDown, &b, None));
        assert_eq!(input.bindings.borrow().active_name(), "resize");

        let escape = CGEvent::new_keyboard_event(None, 53, true).unwrap();
        CGEvent::set_flags(Some(&escape), CGEventFlags::empty());
        assert!(!input.on_event(CGEventType::KeyDown, &escape, None));
        assert_eq!(input.bindings.borrow().active_name(), "default");

        assert!(!input.on_event(CGEventType::KeyDown, &a, None));
        assert!(matches!(
            wm_rx.try_recv().unwrap().1,
            WmEvent::Command(WmCommand::Wm(wm_controller::WmCmd::ReloadConfig))
        ));
        assert!(wm_rx.try_recv().is_err());
    }

    #[test]
    fn normal_command_after_binding_mode_transition_still_runs() {
        let (input, mut wm_rx, _) = input();
        input.update_binding_specs(vec![
            ("default".into(), vec![
                (
                    "A".into(),
                    WmCommand::Wm(wm_controller::WmCmd::BindingMode("other".into())),
                ),
                ("A".into(), WmCommand::Wm(wm_controller::WmCmd::ReloadConfig)),
            ]),
            ("other".into(), vec![]),
        ]);
        input.bindings.borrow_mut().enable();

        let a = CGEvent::new_keyboard_event(None, 0, true).unwrap();
        assert!(!input.on_event(CGEventType::KeyDown, &a, None));
        assert_eq!(input.bindings.borrow().active_name(), "other");
        assert!(matches!(
            wm_rx.try_recv().unwrap().1,
            WmEvent::Command(WmCommand::Wm(wm_controller::WmCmd::ReloadConfig))
        ));
    }

    #[test]
    fn rebuilt_modes_resolve_generic_modifiers_on_both_sides() {
        let (input, _, _) = input();
        input.update_binding_specs(vec![
            ("default".into(), vec![(
                "Ctrl + A".into(),
                WmCommand::Wm(wm_controller::WmCmd::ReloadConfig),
            )]),
            ("other".into(), vec![(
                "Alt + B".into(),
                WmCommand::Wm(wm_controller::WmCmd::ReloadConfig),
            )]),
        ]);
        let (recovery, _) = tokio::sync::mpsc::unbounded_channel();
        input.on_request(Request::EnableHotkeys, &recovery);
        input.on_request(Request::SetBindingMode("other".into()), &recovery);
        input.on_request(Request::KeyboardLayoutChanged, &recovery);
        for side in [Modifiers::ALT_LEFT, Modifiers::ALT_RIGHT] {
            assert!(input.bindings.borrow().commands(&Hotkey::new(side, KeyCode::KeyB)).is_some());
        }
        input.on_request(Request::SetBindingMode("default".into()), &recovery);
        for side in [Modifiers::CONTROL_LEFT, Modifiers::CONTROL_RIGHT] {
            assert!(input.bindings.borrow().commands(&Hotkey::new(side, KeyCode::KeyA)).is_some());
        }
    }

    #[test]
    fn releases_reach_reactor_with_drag_drop_disabled() {
        for enabled in [false, true] {
            for (event_type, cg_button, button) in [
                (
                    CGEventType::LeftMouseUp,
                    objc2_core_graphics::CGMouseButton::Left,
                    crate::actor::drag::MouseButton::Left,
                ),
                (
                    CGEventType::RightMouseUp,
                    objc2_core_graphics::CGMouseButton::Right,
                    crate::actor::drag::MouseButton::Right,
                ),
            ] {
                let (input, _, mut events_rx) = input();
                input.state.borrow_mut().mouse_features_enabled = enabled;
                input.state.borrow_mut().event_processing_enabled = true;
                // Native AX moves/resizes can acquire a drag regardless of drag_drop.enabled.
                input.native_motion_active.store(true, Ordering::Release);
                assert_ne!(input.desired_event_mask() & (1u64 << event_type.0), 0);
                let event =
                    CGEvent::new_mouse_event(None, event_type, CGPoint::new(20.0, 30.0), cg_button)
                        .unwrap();
                assert!(input.on_event(event_type, &event, None));
                assert!(matches!(
                    events_rx.try_recv().unwrap().1,
                    Event::MouseReleased { button: released, point }
                        if released == button && point == CGPoint::new(20.0, 30.0)
                ));
            }
        }
    }

    #[test]
    fn captured_release_delivers_its_own_pointer_position_before_mouse_up() {
        use objc2_core_graphics::CGMouseButton;

        use crate::actor::drag::MouseButton;

        let (input, _, mut events) = input();
        input.state.borrow_mut().captured_button = Some(MouseButton::Left);
        let point = CGPoint::new(1441., 100.);
        let release =
            CGEvent::new_mouse_event(None, CGEventType::LeftMouseUp, point, CGMouseButton::Left)
                .unwrap();
        assert!(!input.on_event(CGEventType::LeftMouseUp, &release, None));
        assert!(
            matches!(events.try_recv().unwrap().1, Event::DragMotion(motion) if motion.point == point)
        );
        assert!(matches!(
            events.try_recv().unwrap().1,
            Event::MouseReleased { button: MouseButton::Left, point: released } if released == point
        ));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn non_owning_release_does_not_clear_the_captured_button() {
        let (input, _, mut events_rx) = input();
        {
            let mut state = input.state.borrow_mut();
            state.mouse_features_enabled = true;
            state.captured_button = Some(crate::actor::drag::MouseButton::Left);
        }
        let right_up = CGEvent::new_mouse_event(
            None,
            CGEventType::RightMouseUp,
            CGPoint::new(20.0, 30.0),
            objc2_core_graphics::CGMouseButton::Right,
        )
        .unwrap();
        assert!(input.on_event(CGEventType::RightMouseUp, &right_up, None));
        assert_eq!(
            input.state.borrow().captured_button,
            Some(crate::actor::drag::MouseButton::Left)
        );
        assert!(matches!(events_rx.try_recv().unwrap().1, Event::MouseReleased {
            button: crate::actor::drag::MouseButton::Right,
            ..
        }));
    }

    #[test]
    fn queued_drags_deliver_each_gestures_last_motion() {
        use objc2_core_graphics::CGMouseButton;

        for (modifier, cancel) in [(false, false), (true, false), (true, true)] {
            let (input, _, mut events) = input();
            input.native_motion_active.store(!modifier, Ordering::Release);
            window_server::set_window_under_cursor_override(Some(None));
            window_server::set_window_at_point_regions(Some(vec![]));
            for (event_type, x) in [
                (CGEventType::LeftMouseDown, 100.),
                (CGEventType::LeftMouseDragged, 110.),
                (CGEventType::LeftMouseDragged, 120.),
                (CGEventType::LeftMouseUp, 130.),
                (CGEventType::LeftMouseDown, 1400.),
                (CGEventType::LeftMouseDragged, 1410.),
                (CGEventType::LeftMouseDragged, 1420.),
            ] {
                if cancel && event_type == CGEventType::LeftMouseUp {
                    let (recovery, _) = tokio::sync::mpsc::unbounded_channel();
                    input.on_request(Request::SetEventProcessing(true), &recovery);
                    continue;
                }
                let event = CGEvent::new_mouse_event(
                    None,
                    event_type,
                    CGPoint::new(x, 100.),
                    CGMouseButton::Left,
                )
                .unwrap();
                if modifier {
                    CGEvent::set_flags(Some(&event), CGEventFlags::MaskSecondaryFn);
                }
                input.on_event(event_type, &event, None);
            }
            window_server::set_window_at_point_regions(None);
            window_server::set_window_under_cursor_override(None);
            let mut positions = Vec::new();
            while let Ok((_, event)) = events.try_recv() {
                match event {
                    Event::DragMotionPending(publisher) => {
                        positions.push(Some(publisher.take_latest().unwrap().point.x));
                    }
                    Event::MouseReleased { .. } | Event::DragCancel => positions.push(None),
                    _ => {}
                }
            }
            assert_eq!(
                positions,
                [Some(120.), None, Some(1420.)],
                "modifier={modifier} cancel={cancel}"
            );
        }
    }

    #[test]
    fn drag_motion_uses_rewritten_event_position() {
        for (event_type, button, cg_button) in [
            (
                CGEventType::LeftMouseDragged,
                crate::actor::drag::MouseButton::Left,
                objc2_core_graphics::CGMouseButton::Left,
            ),
            (
                CGEventType::RightMouseDragged,
                crate::actor::drag::MouseButton::Right,
                objc2_core_graphics::CGMouseButton::Right,
            ),
        ] {
            let (input, _, mut events) = input();
            input.state.borrow_mut().captured_button = Some(button);
            let event =
                CGEvent::new_mouse_event(None, event_type, CGPoint::new(99.0, 20.0), cg_button)
                    .unwrap();
            let target = CGPoint::new(6.0, 920.0);
            // Horizontal warping rewrites the event before the drag publisher sees it.
            CGEvent::set_location(Some(&event), target);
            assert!(!input.on_event(event_type, &event, None));
            let Event::DragMotionPending(publisher) = events.try_recv().unwrap().1 else {
                panic!("expected drag motion");
            };
            assert_eq!(publisher.take_latest().unwrap().point, target);
        }
    }

    #[test]
    fn drag_motion_publishes_only_for_captured_or_native_drags() {
        let (input, _, mut events_rx) = input();
        let event = CGEvent::new_mouse_event(
            None,
            CGEventType::LeftMouseDragged,
            CGPoint::new(20.0, 30.0),
            objc2_core_graphics::CGMouseButton::Left,
        )
        .unwrap();
        assert!(input.on_event(CGEventType::LeftMouseDragged, &event, None));
        assert!(events_rx.try_recv().is_err());

        input.state.borrow_mut().captured_button = Some(crate::actor::drag::MouseButton::Left);
        assert!(!input.on_event(CGEventType::LeftMouseDragged, &event, None));
        let Event::DragMotionPending(publisher) = events_rx.try_recv().unwrap().1 else {
            panic!("expected captured drag motion");
        };
        publisher.take_latest();

        input.state.borrow_mut().captured_button = None;
        input.native_motion_active.store(true, Ordering::Release);
        assert!(input.on_event(CGEventType::LeftMouseDragged, &event, None));
        assert!(matches!(
            events_rx.try_recv().unwrap().1,
            Event::DragMotionPending(_)
        ));
    }

    #[test]
    fn tap_recovery_discards_cached_keys_and_uses_live_flags() {
        let mut state = State::default();
        state.pressed_keys.insert(KeyCode::ShiftLeft);
        state.pressed_keys.insert(KeyCode::KeyA);

        let live_flags = CGEventFlags::MaskShift | CGEventFlags::MaskCommand;
        state.reconcile_after_event_tap_reenabled(live_flags);

        assert!(state.pressed_keys.is_empty());
        assert_eq!(state.current_flags, live_flags);
    }
}

impl Input {
    fn native_gesture_forward(
        &self,
        ty: CGEventType,
        event: &CGEvent,
        proxy: Option<CGEventTapProxy>,
    ) -> bool {
        let mut filter = self.gesture_filter.borrow_mut();
        filter.forward(
            ty,
            event,
            || self.gesture_control.ownership_guard(),
            |held| {
                if let Some(proxy) = proxy {
                    // The proxy is valid only during this tap callback. Held events
                    // must reach downstream taps before the current event returns.
                    unsafe { CGEvent::tap_post_event(proxy, Some(held)) };
                } else {
                    CGEvent::post(CGTapLoc::SessionEventTap, Some(held));
                }
            },
        )
    }

    fn reset_gestures(&self) {
        self.gesture_control.reset(&self.events_tx);
        self.gesture_filter.borrow_mut().reset();
    }
}
